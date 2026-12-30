use tao::platform::windows::WindowExtWindows as _;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::Utc;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use serde_json::{json, Value};
use tao::dpi::{LogicalPosition, LogicalSize, Position, Size};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowBuilderExtWindows;
use tao::window::{Window, WindowBuilder};
use uuid::Uuid;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment;
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, Theme, WebView, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
};

use crate::engine::{
    apply_dwm_window_style, attach_accelerator_hook,
    attach_tab_com_hooks, bring_webview_to_front, capture_preview_async, create_shared_environment,
    encode_png_data_url, fetch_rss_feed_async, fetch_suggestions_async, go_back, go_forward,
    inspect_unpacked_extension, install_extension_from_store_async, parse_store_extension_id, sync_profile_extensions, attach_popup_close_hook,
    run_edit_command,
    query_renderer_memory_mb, query_webview_favicon, reload,
    set_chrome_transparent, set_low_memory, set_muted, set_preferred_color_scheme,
    set_window_class_bg, set_zoom, stop_loading, trim_process_tree_working_set, EngineEvent,
    FilterContext, PreviewPurpose,
};
use crate::prefs::{
    AddressPlace, GpuMode, Look, NewTabPlace, Preferences, TabsLayout, WindowControlsStyle,
};
use crate::scripts;
use crate::shield::{normalize_host, strip_click_ids, Shield};
use crate::state::{
    build_suggestions, display_host_or_url, extract_unread_count, prune_archived_tabs,
    normalize_bookmark_folder, reconcile_bookmark_folders, resolve_input, ArchivedTab, Bookmark,
    ClosedTab, ExtensionItem, HistoryEntry, HomeTile, PinFolder, Profile, SessionFile, Space,
    SplitPair, Suggestion, Tab, TabGroup, Veil, DEFAULT_BOOKMARK_FOLDER,
};
use crate::store;
use crate::ui;

use crate::extensions::{ExtensionPage, Wanted};
use crate::popup::{
    clamp_popup_size, is_sign_in_popup, place_popup, popup_init_script, DEFAULT_EXTENSION_HEIGHT,
    DEFAULT_EXTENSION_WIDTH, DEFAULT_SIGN_IN_HEIGHT, DEFAULT_SIGN_IN_WIDTH, POPUP_ID,
};
use std::cell::{Cell, RefCell};
use std::num::NonZeroIsize;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use wry::raw_window_handle::{HandleError, HasWindowHandle, Win32WindowHandle, WindowHandle};

const PRIVATE_PROFILE: &str = "sift_private";
const UI_PROFILE: &str = "sift_ui";
const PEEK_ID: &str = "sift-peek";

struct StackedPopup {
    webview: WebView,
    width: f64,
    height: f64,
    pos: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingPreview {
    OverlayBackdrop,
    PageContextMenu,
    PeekBackdrop,
    MorphBackdrop,
}

struct App {
    main_window: Window,
    chrome_wv: WebView,
    env: ICoreWebView2Environment,
    proxy: EventLoopProxy<EngineEvent>,
    filter_ctx: Arc<RwLock<FilterContext>>,
    tab_wvs: HashMap<String, WebView>,
    peek_wv: Option<WebView>,
    peek_url: Option<String>,
    popup_wv: Option<WebView>,
    popup_stack: Vec<StackedPopup>,
    popup_width: f64,
    popup_height: f64,
    popup_pos: Option<(f64, f64)>,
    popup_private: bool,
    popup_drag: Option<(f64, f64, f64, f64)>,

    prefs: Preferences,
    session: SessionFile,
    bookmarks: Vec<Bookmark>,
    bookmark_folders: Vec<String>,
    history: Vec<HistoryEntry>,
    downloads: Vec<crate::state::DownloadItem>,
    hidden: HashMap<String, Vec<Veil>>,
    site_styles: HashMap<String, String>,
    extensions: Vec<ExtensionItem>,

    closed_tabs: Vec<ClosedTab>,
    recent_tab_ids: Vec<String>,
    overlay_mode: Option<String>,
    overlay_initial_text: String,
    overlay_force_new_tab: bool,
    overlay_target_tab_id: Option<String>,
    overlay_backdrop_snap: Option<String>,
    peek_backdrop_snap: Option<String>,

    find_open: bool,
    find_count: usize,
    page_ctx_open: bool,
    pending_page_ctx: Option<Value>,
    /// Menu waiting for the UI to draw the page snapshot before the page hides.
    page_ctx_awaiting: Option<u64>,
    /// Tab and extension ID waiting for the user to confirm an install.
    pending_store_install: Option<(String, String)>,
    /// Tab whose "Add to Sift" button shows install progress.
    store_install_tab: Option<String>,

    browser_sources: Vec<store::BrowserImportSource>,
    last_import_summary: Option<String>,
    arc_undo_snapshot: Option<Preferences>,
    arc_report: Option<String>,

    preview_seq: u64,
    overlay_seq: u64,
    pending_previews: HashMap<u64, PendingPreview>,

    suggest_seq: u64,
    pending_suggest_target: HashMap<u64, String>,
    last_local_suggestions: HashMap<u64, Vec<Suggestion>>,

    fullscreen: bool,
    gpu_restart_needed: bool,
    site_strip_open: bool,
    morph_omni_open: bool,
    morph_snap_ready: bool,
    pending_split_ratio: Option<f64>,
    anim_side_w: Option<f64>,
    anim_start_w: f64,
    anim_target_w: f64,
    anim_step: u8,
    anim_gen: u64,
    theme_image_shared: Arc<RwLock<Option<String>>>,
    window_revealed: bool,
    last_ram_trim_ts: i64,
    save_dirty: Cell<bool>,
    save_scheduled: Cell<bool>,
    chrome_dirty: Cell<bool>,
    chrome_scheduled: Cell<bool>,
}

impl App {
    fn effective_dark(&self) -> bool {
        match self.prefs.look {
            Look::Light => false,
            Look::Dark => true,
            Look::System => store::windows_prefers_dark(),
        }
    }

    fn wry_theme(&self) -> Theme {
        match self.prefs.look {
            Look::Light => Theme::Light,
            Look::Dark => Theme::Dark,
            Look::System => Theme::Auto,
        }
    }

    fn active_space_id(&self) -> String {
        self.session.active_space_id.clone()
    }

    fn active_tab_id(&self) -> Option<String> {
        self.session
            .active_tab_by_space
            .get(&self.session.active_space_id)
            .cloned()
            .or_else(|| {
                self.session
                    .tabs
                    .iter()
                    .find(|t| t.space_id == self.session.active_space_id)
                    .map(|t| t.id.clone())
            })
    }

    fn active_tab(&self) -> Option<&Tab> {
        let id = self.active_tab_id()?;
        self.session.tabs.iter().find(|t| t.id == id)
    }

    fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        let id = self.active_tab_id()?;
        self.session.tabs.iter_mut().find(|t| t.id == id)
    }

    fn touch_tab_mru(&mut self, tab_id: &str) {
        self.recent_tab_ids.retain(|id| id != tab_id);
        self.recent_tab_ids.insert(0, tab_id.to_string());
        if self.recent_tab_ids.len() > 40 {
            self.recent_tab_ids.truncate(40);
        }
        let now = Utc::now().timestamp();
        if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tab_id) {
            t.last_touched = now;
        }
    }

    fn active_profile_id(&self) -> String {
        self.session
            .spaces
            .iter()
            .find(|s| s.id == self.session.active_space_id)
            .map(|s| s.profile_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| self.session.active_profile_id.clone())
    }

    fn profile_by_id(&self, id: &str) -> Profile {
        self.session
            .profiles
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .unwrap_or_else(Profile::personal)
    }

    fn save_all(&self) {
        self.save_dirty.set(true);
        if self.save_scheduled.replace(true) {
            return;
        }
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let _ = proxy.send_event(EngineEvent::FlushSave);
        });
    }

    fn flush_save(&self) {
        self.save_scheduled.set(false);
        if !self.save_dirty.replace(false) {
            return;
        }
        let pid = self.active_profile_id();
        store::save_json("settings.json", &self.prefs);
        let mut session = self.session.clone();
        for tab in &mut session.tabs {
            tab.favicon_data = None;
        }
        store::save_json("session.json", &session);
        store::save_json(&store::scoped_store_name("bookmarks", &pid), &self.bookmarks);
        store::save_json(
            &store::scoped_store_name("bookmark-folders", &pid),
            &self.bookmark_folders,
        );
        store::save_json(&store::scoped_store_name("history", &pid), &self.history);
        store::save_json("downloads.json", &self.downloads);
        store::save_json("hidden.json", &self.hidden);
        store::save_json("styles.json", &self.site_styles);
        store::save_json("extensions.json", &self.extensions);
    }

    fn sync_filter_context(&self) {
        if let Ok(mut ctx) = self.filter_ctx.write() {
            ctx.shield = Shield::new(
                self.prefs.shielded,
                self.prefs.paused_shield_hosts.clone(),
                &self.prefs.custom_filters,
            );
            ctx.sends_gpc = self.prefs.sends_privacy_signal;
        }
        if let Ok(mut img) = self.theme_image_shared.write() {
            *img = self.prefs.home_tuning.image_path.clone();
        }
    }

    fn is_dusk_active(&self, host: Option<&str>) -> bool {
        if self.prefs.dusk_paused_everywhere {
            return false;
        }
        if let Some(h) = host {
            if let Some(&override_val) = self.prefs.dusk_sites.get(h) {
                return override_val;
            }
        }
        self.prefs.darkens_pages && self.effective_dark()
    }

    fn curtain_css_for(&self, host: Option<&str>) -> String {
        let Some(h) = host else { return String::new() };
        self.hidden
            .get(h)
            .map(|list| list.iter().map(|v| v.css_rule()).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }

    fn site_css_for(&self, host: Option<&str>) -> String {
        if !self.prefs.sites_styles {
            return String::new();
        }
        host.and_then(|h| self.site_styles.get(h).cloned())
            .unwrap_or_default()
    }

    fn sidebar_rest_width(&self) -> f64 {
        let is_icons = self.prefs.tabs_layout == TabsLayout::Icons
            || (self.prefs.narrows_to_icons && self.prefs.narrowed);
        let side_hidden = self.prefs.tabs_layout == TabsLayout::Top
            || (self.prefs.sidebar_folded && !self.prefs.fold_to_icons);
        if side_hidden {
            0.0
        } else if is_icons || (self.prefs.sidebar_folded && self.prefs.fold_to_icons) {
            54.0
        } else {
            self.prefs.side_width
        }
    }

    fn toggle_sidebar_animated(&mut self) {
        let start_w = self.anim_side_w.unwrap_or_else(|| self.sidebar_rest_width());
        self.prefs.sidebar_folded = !self.prefs.sidebar_folded;
        let target_w = self.sidebar_rest_width();

        if !self.prefs.reduce_animations
            && (start_w - target_w).abs() > 1.0
            && self.prefs.tabs_layout != TabsLayout::Top
        {
            self.anim_gen = self.anim_gen.wrapping_add(1);
            self.anim_start_w = start_w;
            self.anim_target_w = target_w;
            self.anim_step = 0;
            self.anim_side_w = Some(start_w);
            let anim_id = self.anim_gen;
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                for _ in 0..14 {
                    std::thread::sleep(Duration::from_millis(14));
                    if proxy.send_event(EngineEvent::AnimTick(anim_id)).is_err() {
                        break;
                    }
                }
            });
        } else {
            self.anim_side_w = None;
        }
        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
    }

    fn step_animation(&mut self, anim_id: u64) {
        if anim_id != self.anim_gen || self.anim_side_w.is_none() {
            return;
        }
        self.anim_step += 1;
        const TOTAL: u8 = 14;
        if self.anim_step >= TOTAL {
            self.anim_side_w = None;
        } else {
            let t = self.anim_step as f64 / TOTAL as f64;
            let ease = 1.0 - (1.0 - t).powi(3);
            let cur = self.anim_start_w + (self.anim_target_w - self.anim_start_w) * ease;
            self.anim_side_w = Some(cur);
        }
        self.layout_webviews();
    }

    /// Computes exact `#card-shell` logical bounds inside `main_window`.
    fn card_logical_rect(&self) -> (f64, f64, f64, f64) {
        let scale = self.main_window.scale_factor();
        let size = self.main_window.inner_size().to_logical::<f64>(scale);
        let w = size.width.max(200.0);
        let h = size.height.max(120.0);

        if self.fullscreen {
            return (0.0, 0.0, w, h);
        }

        let side_hidden = self.prefs.tabs_layout == TabsLayout::Top
            || (self.prefs.sidebar_folded && !self.prefs.fold_to_icons);
        let side_w = self.anim_side_w.unwrap_or_else(|| self.sidebar_rest_width());

        let show_stage_toolbar = self.prefs.tabs_layout != TabsLayout::Top
            && (side_hidden || (self.prefs.address_shown && self.prefs.address_place == AddressPlace::Page));
        let mut top_h = if self.prefs.tabs_layout == TabsLayout::Top {
            if self.prefs.compact_strip { 36.0 } else { 52.0 }
        } else if show_stage_toolbar {
            40.0
        } else {
            0.0
        };

        let active_tab = self.active_tab();
        let active_blank = active_tab.map(|t| t.is_blank()).unwrap_or(true);
        let active_internal = active_tab.map(|t| t.is_internal()).unwrap_or(false);
        let show_bm = self.prefs.bookmarks_bar
            && !self.prefs.bookmarks_side
            && (!self.prefs.bookmarks_new_tab_only || active_blank);
        if show_bm {
            top_h += 30.0;
        }
        if self.site_strip_open && !active_blank && !active_internal {
            top_h += 44.0;
        }
        if self.morph_omni_open && !active_blank {
            top_h += 48.0;
        }
        let space_id = self.active_space_id();
        let active_split = self.active_tab_id().is_some_and(|aid| {
            self.session
                .splits
                .iter()
                .any(|s| s.space_id == space_id && (s.left_id == aid || s.right_id == aid))
        });
        if active_split && self.prefs.split_controls {
            top_h += 32.0;
        }
        if self.find_open {
            top_h += 40.0;
        }

        let use_card = self.prefs.cards && self.prefs.tabs_layout != TabsLayout::Top;
        let gap = if use_card { 8.0 } else { 0.0 };
        let border = if use_card { 1.0 } else { 0.0 };

        let x = match self.prefs.tabs_layout {
            TabsLayout::Right => gap + border,
            TabsLayout::Top => 0.0,
            TabsLayout::Left | TabsLayout::Icons => {
                if side_w > 0.0 {
                    side_w + border
                } else {
                    gap + border
                }
            }
        };

        let right_margin = if use_card { gap + border } else { 0.0 };
        let right_side_w = if self.prefs.tabs_layout == TabsLayout::Right {
            side_w
        } else {
            0.0
        };
        let left_taken = if self.prefs.tabs_layout == TabsLayout::Right {
            gap + border
        } else {
            x
        };

        let y = top_h + gap + border;
        let card_w = (w - left_taken - right_side_w - right_margin).max(10.0);
        let card_h = (h - y - gap - border).max(10.0);
        (x, y, card_w, card_h)
    }

    fn make_rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            position: Position::Logical(LogicalPosition::new(x, y)),
            size: Size::Logical(LogicalSize::new(w.max(1.0), h.max(1.0))),
        }
    }

    fn next_preview_seq(&mut self, purpose: PendingPreview) -> u64 {
        self.preview_seq += 1;
        let seq = self.preview_seq;
        self.pending_previews.insert(seq, purpose);
        seq
    }

    fn layout_webviews(&mut self) {
        let scale = self.main_window.scale_factor();
        let win_l = self.main_window.inner_size().to_logical::<f64>(scale);
        let _ = self
            .chrome_wv
            .set_bounds(Self::make_rect(0.0, 0.0, win_l.width, win_l.height));

        let (cx, cy, cw, ch) = self.card_logical_rect();
        let space_id = self.active_space_id();
        let active_id = self.active_tab_id();

        let split = active_id.as_ref().and_then(|aid| {
            self.session
                .splits
                .iter()
                .find(|s| s.space_id == space_id && (&s.left_id == aid || &s.right_id == aid))
                .cloned()
        });

        let mut visible_ids: Vec<(String, Rect)> = Vec::new();
        if let Some(sp) = split {
            let ratio = self.pending_split_ratio.unwrap_or(sp.ratio).clamp(0.2, 0.8);
            let left_w = (cw * ratio - 5.0).max(20.0);
            let right_x = cx + left_w + 10.0;
            let right_w = (cw - left_w - 10.0).max(20.0);
            if self.session.tabs.iter().any(|t| t.id == sp.left_id && !t.is_blank() && !t.is_internal()) {
                self.ensure_tab_webview(&sp.left_id);
                visible_ids.push((sp.left_id, Self::make_rect(cx, cy, left_w, ch)));
            }
            if self.session.tabs.iter().any(|t| t.id == sp.right_id && !t.is_blank() && !t.is_internal()) {
                self.ensure_tab_webview(&sp.right_id);
                visible_ids.push((sp.right_id, Self::make_rect(right_x, cy, right_w, ch)));
            }
        } else if let Some(aid) = active_id {
            if self.session.tabs.iter().any(|t| t.id == aid && !t.is_blank() && !t.is_internal()) {
                self.ensure_tab_webview(&aid);
                visible_ids.push((aid, Self::make_rect(cx, cy, cw, ch)));
            }
        }

        // Hide all child page webviews whenever unified chrome overlay, page context menu, Peek, or Morph Omnibox backdrop hides them
        let chrome_covers_stage = self.overlay_mode.is_some()
            || self.page_ctx_open
            || self.peek_wv.is_some()
            || (self.morph_omni_open && self.morph_snap_ready);

        for (tid, wv) in &self.tab_wvs {
            if let Some((_, rect)) = visible_ids.iter().find(|(id, _)| id == tid) {
                let _ = wv.set_bounds(*rect);
                let _ = wv.set_visible(!chrome_covers_stage);
                if self.prefs.low_memory_mode {
                    set_low_memory(wv, false);
                }
                if !chrome_covers_stage {
                    bring_webview_to_front(wv);
                }
            } else {
                let _ = wv.set_visible(false);
                if self.prefs.low_memory_mode {
                    set_low_memory(wv, true);
                }
            }
        }

        if self.prefs.low_memory_mode {
            let viewing_web = !visible_ids.is_empty()
                && !chrome_covers_stage
                && !self.morph_omni_open
                && !self.site_strip_open
                && !self.find_open;
            set_low_memory(&self.chrome_wv, viewing_web);
        }

        if let Some(pwv) = &self.peek_wv {
            let show_peek = self.overlay_mode.is_none() && !self.page_ctx_open;
            let pw = (cw * 0.82).max(240.0);
            let px = cx + (cw - pw) * 0.5;
            let py = cy + 14.0 + 36.0;
            let ph = (ch - 72.0).max(180.0);
            let _ = pwv.set_bounds(Self::make_rect(px, py, pw, ph));
            let _ = pwv.set_visible(show_peek);
            if show_peek {
                bring_webview_to_front(pwv);
            }
        }

        for stacked in &self.popup_stack {
            let _ = stacked.webview.set_visible(false);
        }
        if let Some(popup) = &self.popup_wv {
            let show_popup = self.overlay_mode.is_none() && !self.page_ctx_open;
            let (px, py, pw, ph) = place_popup(
                (cx, cy, cw, ch),
                (self.popup_width, self.popup_height),
                self.popup_pos,
            );
            let _ = popup.set_bounds(Self::make_rect(px, py, pw, ph));
            let _ = popup.set_visible(show_popup);
            if show_popup {
                bring_webview_to_front(popup);
            }
        }
    }

    fn ensure_tab_webview(&mut self, tab_id: &str) {
        if self.tab_wvs.contains_key(tab_id) {
            return;
        }
        let Some(tab) = self.session.tabs.iter().find(|t| t.id == tab_id).cloned() else {
            return;
        };
        if tab.is_blank() || tab.is_internal() {
            return;
        }
        self.enforce_live_tab_cap();
        let space = self
            .session
            .spaces
            .iter()
            .find(|s| s.id == tab.space_id)
            .cloned()
            .unwrap_or_else(Space::personal);

        let host = tab.host();
        let shield_css = {
            let ctx = self.filter_ctx.read().unwrap();
            ctx.shield.cosmetic_css_for(host.as_deref())
        };
        let yt_block = self.prefs.shielded
            && !host
                .as_deref()
                .map(|h| {
                    let ctx = self.filter_ctx.read().unwrap();
                    ctx.shield.is_paused(Some(h))
                })
                .unwrap_or(false);
        let curtain_css = self.curtain_css_for(host.as_deref());
        let site_css = self.site_css_for(host.as_deref());
        let dusk_active = self.is_dusk_active(host.as_deref());

        // Only Sift's injected script knows this, so pages cannot forge messages.
        let message_key = Uuid::new_v4().simple().to_string();
        let init_js = scripts::build_page_init_script(
            &message_key,
            &shield_css,
            yt_block,
            &curtain_css,
            &site_css,
            dusk_active,
            self.prefs.backspace_back,
            false,
        );

        let (cx, cy, cw, ch) = self.card_logical_rect();
        let tid_title = tab.id.clone();
        let proxy_title = self.proxy.clone();
        let tid_load = tab.id.clone();
        let proxy_load = self.proxy.clone();
        let tid_ipc = tab.id.clone();
        let proxy_ipc = self.proxy.clone();
        let space_nw = tab.space_id.clone();
        let proxy_nw = self.proxy.clone();
        let tid_nav = tab.id.clone();
        let filter_nav = self.filter_ctx.clone();
        let dl_dir = PathBuf::from(&self.prefs.downloads_dir);
        let ask_save = self.prefs.asks_where_to_save;
        let proxy_dl1 = self.proxy.clone();
        let proxy_dl2 = self.proxy.clone();

        let profile_name = if tab.private {
            PRIVATE_PROFILE.to_string()
        } else {
            let prof_id = if space.profile_id.is_empty() {
                &self.session.active_profile_id
            } else {
                &space.profile_id
            };
            self.profile_by_id(prof_id).webview_profile_name()
        };
        let popup_host = PopupHost {
            window: self.main_window.hwnd(),
            private: tab.private,
            profile_name: profile_name.clone(),
            space_id: tab.space_id.clone(),
            filter_ctx: self.filter_ctx.clone(),
            proxy: self.proxy.clone(),
        };

        let mut builder = WebViewBuilder::new()
            .with_environment(self.env.clone())
            .with_bounds(Self::make_rect(cx, cy, cw, ch))
            .with_theme(self.wry_theme())
            .with_browser_extensions_enabled(true)
            .with_devtools(true)
            .with_default_context_menus(false)
            .with_browser_accelerator_keys(false)
            .with_url(&tab.url)
            .with_initialization_script(&init_js)
            .with_document_title_changed_handler(move |title| {
                let _ = proxy_title.send_event(EngineEvent::TabTitle {
                    tab_id: tid_title.clone(),
                    title,
                });
            })
            .with_on_page_load_handler(move |ev, url| {
                let started = matches!(ev, PageLoadEvent::Started);
                let _ = proxy_load.send_event(EngineEvent::TabLoad {
                    tab_id: tid_load.clone(),
                    started,
                    url,
                });
            })
            .with_navigation_handler(move |url| {
                if let Ok(mut ctx) = filter_nav.write() {
                    ctx.tab_urls.insert(tid_nav.clone(), url);
                }
                true
            })
            .with_new_window_req_handler(move |url, features| {
                handle_new_window(&popup_host, &proxy_nw, &space_nw, url, features)
            })
            .with_download_started_handler(move |url, dest| {
                let filename = dest
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("download")
                    .to_string();
                let final_path = if ask_save {
                    if let Some(chosen) = rfd::FileDialog::new().set_file_name(&filename).save_file()
                    {
                        chosen
                    } else {
                        return false;
                    }
                } else {
                    let _ = std::fs::create_dir_all(&dl_dir);
                    dl_dir.join(&filename)
                };
                *dest = final_path.clone();
                let _ = proxy_dl1.send_event(EngineEvent::DownloadStarted {
                    id: Uuid::new_v4().to_string(),
                    url,
                    filename,
                    save_path: final_path.to_string_lossy().to_string(),
                });
                true
            })
            .with_download_completed_handler(move |url, path, success| {
                let _ = proxy_dl2.send_event(EngineEvent::DownloadFinished {
                    url,
                    path: path.map(|p| p.to_string_lossy().to_string()),
                    success,
                });
            })
            .with_ipc_handler(move |req| {
                if let Some(raw) = unwrap_page_message(req.body(), &message_key) {
                    let _ = proxy_ipc.send_event(EngineEvent::PageMessage {
                        tab_id: tid_ipc.clone(),
                        raw,
                    });
                }
            });

        // Private tabs use their own profile name, so turning an extension off
        // for them can never turn it off for normal tabs.
        builder = builder
            .with_incognito(tab.private)
            .with_profile_name(&profile_name);

        if let Ok(mut ctx) = self.filter_ctx.write() {
            ctx.tab_urls.insert(tab.id.clone(), tab.url.clone());
        }

        if let Ok(wv) = builder.build_as_child(&self.main_window) {
            let dark = self.effective_dark();
            let _ = wv.set_background_color(if dark { (15, 15, 18, 255) } else { (255, 255, 255, 255) });
            set_preferred_color_scheme(&wv, if dark { Look::Dark } else { Look::Light });
            attach_tab_com_hooks(
                tab.id.clone(),
                &wv,
                &self.env,
                self.filter_ctx.clone(),
                self.proxy.clone(),
            );
            if (tab.zoom - 1.0).abs() > 0.01 {
                set_zoom(&wv, tab.zoom);
            }
            if tab.muted {
                set_muted(&wv, true);
            }
            self.sync_extensions(&wv, tab.private);
            self.tab_wvs.insert(tab.id.clone(), wv);
            if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                t.is_live = true;
                t.sleeping = false;
            }
        }
    }

    fn sync_extensions(&self, webview: &WebView, private: bool) {
        let wanted = self
            .extensions
            .iter()
            .map(|e| Wanted {
                item_id: e.id.clone(),
                native_id: e.native_id.clone(),
                dir_path: e.dir_path.clone(),
                enabled: e.enabled,
                allow_private: e.allow_private,
                removed: e.removed,
            })
            .collect();
        if let Err(e) = sync_profile_extensions(webview, wanted, private, self.proxy.clone()) {
            self.show_toast(&format!("Extensions unavailable: {e}"));
        }
    }

    /// Applies an extension change to every profile that has a tab open.
    /// Other profiles catch up when their next tab is created.
    fn sync_all_extensions(&self) {
        for (tab_id, wv) in &self.tab_wvs {
            let private = self.session.tabs.iter().any(|t| &t.id == tab_id && t.private);
            self.sync_extensions(wv, private);
        }
        if let Some(popup) = &self.popup_wv {
            self.sync_extensions(popup, self.popup_private);
        }
        for popup in &self.popup_stack {
            self.sync_extensions(&popup.webview, self.popup_private);
        }
    }

    fn sleep_tab(&mut self, tab_id: &str) {
        if self.tab_wvs.remove(tab_id).is_some() {
            if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                t.is_live = false;
                t.sleeping = true;
                t.loading = false;
                t.playing_audio = false;
            }
            self.push_chrome_state();
        }
    }

    fn reveal_window_once(&mut self) {
        if !self.window_revealed {
            self.window_revealed = true;
            self.main_window.set_visible(true);
            let _ = self.main_window.set_focus();
        }
    }

    fn trim_ram_if_idle(&mut self, force: bool) {
        if self.fullscreen || !self.prefs.low_memory_mode {
            return;
        }
        let now = Utc::now().timestamp();
        if !force && now - self.last_ram_trim_ts < 20 {
            return;
        }
        self.last_ram_trim_ts = now;
        let _ = trim_process_tree_working_set(&self.chrome_wv);
    }

    fn enforce_live_tab_cap(&mut self) {
        const MAX_LIVE_TABS: usize = 3;
        if !self.prefs.low_memory_mode || self.tab_wvs.len() < MAX_LIVE_TABS {
            return;
        }
        let active_id = self.active_tab_id();
        let space_id = self.active_space_id();
        let split_partner = active_id.as_ref().and_then(|aid| {
            self.session.splits.iter().find_map(|s| {
                if &s.left_id == aid {
                    Some(s.right_id.clone())
                } else if &s.right_id == aid {
                    Some(s.left_id.clone())
                } else {
                    None
                }
            })
        });
        let candidate = self
            .session
            .tabs
            .iter()
            .filter(|t| {
                self.tab_wvs.contains_key(&t.id)
                    && active_id.as_deref() != Some(t.id.as_str())
                    && split_partner.as_deref() != Some(t.id.as_str())
                    && !t.playing_audio
                    && !t.has_dirty_input
                    && !t.awake_pinned
                    && !(t.pinned && t.space_id == space_id)
                    && !t
                        .host()
                        .map(|h| self.prefs.awake_sites.contains(&h))
                        .unwrap_or(false)
            })
            .min_by_key(|t| t.last_touched)
            .map(|t| t.id.clone());
        if let Some(victim) = candidate {
            self.sleep_tab(&victim);
        }
    }

    fn internal_tab_title(url: &str) -> &'static str {
        if url.starts_with("sift://welcome") {
            "Welcome to Sift"
        } else if url.starts_with("sift://settings") {
            "Settings"
        } else if url.starts_with("sift://bookmarks") {
            "Bookmarks"
        } else if url.starts_with("sift://history") {
            "History"
        } else if url.starts_with("sift://downloads") {
            "Downloads"
        } else if url.starts_with("sift://archive") {
            "Archive"
        } else {
            "New Tab"
        }
    }

    fn open_internal_tab(&mut self, url: &str) {
        self.close_overlay();
        let base = url.split('?').next().unwrap_or(url);
        let sid = self.active_space_id();
        if let Some(existing_id) = self
            .session
            .tabs
            .iter()
            .find(|t| t.space_id == sid && t.url.split('?').next().unwrap_or(&t.url) == base)
            .map(|t| t.id.clone())
        {
            self.select_tab(&existing_id);
            self.push_chrome_state();
            return;
        }
        if let Some(active) = self.active_tab().cloned() {
            if active.is_blank() && !active.pinned {
                self.navigate_tab(&active.id, base);
                return;
            }
        }
        self.open_new_tab(base, Some(&sid), false, true);
    }

    fn navigate_tab(&mut self, tab_id: &str, raw_url: &str) {
        let cleaned = if raw_url.starts_with("sift://") {
            raw_url.to_string()
        } else if self.prefs.removes_click_ids {
            strip_click_ids(raw_url)
        } else {
            raw_url.to_string()
        };
        let is_internal = cleaned.starts_with("sift://");
        let is_non_web = cleaned.is_empty() || is_internal;
        let was_non_web = self
            .session
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.is_blank() || t.is_internal())
            .unwrap_or(true);
        if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tab_id) {
            t.url = cleaned.clone();
            t.loading = !is_non_web;
            t.progress = if is_non_web { 1.0 } else { 0.25 };
            t.sleeping = false;
            t.reader_mode = false;
            if cleaned.is_empty() {
                t.title = "New Tab".into();
            } else if is_internal {
                t.title = Self::internal_tab_title(&cleaned).to_string();
            } else if t.title.is_empty() || t.title == "New Tab" {
                t.title = display_host_or_url(&cleaned);
            }
        }
        if is_non_web {
            self.tab_wvs.remove(tab_id);
        } else if was_non_web {
            self.ensure_tab_webview(tab_id);
        } else if let Some(wv) = self.tab_wvs.get(tab_id) {
            let _ = wv.load_url(&cleaned);
        } else {
            self.ensure_tab_webview(tab_id);
        }
        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
    }

    fn open_new_tab(
        &mut self,
        url: &str,
        space_id: Option<&str>,
        private: bool,
        select: bool,
    ) -> String {
        let sid = space_id
            .map(ToString::to_string)
            .unwrap_or_else(|| self.active_space_id());

        if url.is_empty() && !private && !self.prefs.new_tab_every_time {
            let active_id = self.active_tab_id();
            if let Some(existing) = self
                .session
                .tabs
                .iter()
                .find(|t| {
                    t.space_id == sid
                        && t.is_blank()
                        && !t.pinned
                        && active_id.as_deref() != Some(t.id.as_str())
                })
                .map(|t| t.id.clone())
            {
                if select {
                    self.select_tab(&existing);
                }
                return existing;
            }
        }

        let mut tab = Tab::new(&sid, url, private || self.prefs.new_tabs_are_private);
        if tab.is_internal() {
            tab.title = Self::internal_tab_title(url).to_string();
        }
        tab.zoom = self.prefs.page_zoom;
        let tid = tab.id.clone();

        let insert_idx = match self.prefs.new_tab_place {
            NewTabPlace::Next => self
                .active_tab_id()
                .and_then(|aid| self.session.tabs.iter().position(|t| t.id == aid))
                .map(|p| p + 1)
                .unwrap_or(self.session.tabs.len()),
            NewTabPlace::End => self.session.tabs.len(),
        };
        self.session.tabs.insert(insert_idx, tab);

        if select {
            self.select_tab(&tid);
        } else if !self.prefs.lazy_tabs && !url.is_empty() && !url.starts_with("sift://") {
            self.ensure_tab_webview(&tid);
        }
        self.push_chrome_state();
        self.save_all();
        tid
    }

    fn select_tab(&mut self, tab_id: &str) {
        if let Some(prev_aid) = self.active_tab_id() {
            if prev_aid != tab_id {
                let prev_playing = self
                    .session
                    .tabs
                    .iter()
                    .find(|t| t.id == prev_aid)
                    .map(|t| t.playing_audio)
                    .unwrap_or(false);
                if let Some(prev_wv) = self.tab_wvs.get(&prev_aid) {
                    if self.prefs.floating_video_on_leave && prev_playing {
                        let _ = prev_wv.evaluate_script(
                            "window.__siftEnterPiPIfPlaying && window.__siftEnterPiPIfPlaying();",
                        );
                    }
                    capture_preview_async(
                        prev_wv,
                        self.proxy.clone(),
                        PreviewPurpose::TabThumbnail(prev_aid),
                    );
                }
            }
        }
        if let Some(tab) = self.session.tabs.iter().find(|t| t.id == tab_id).cloned() {
            self.session.active_space_id = tab.space_id.clone();
            self.session
                .active_tab_by_space
                .insert(tab.space_id, tab.id.clone());
            self.touch_tab_mru(tab_id);
            if self.prefs.floating_video_on_leave {
                if let Some(wv) = self.tab_wvs.get(tab_id) {
                    let _ = wv.evaluate_script(
                        "window.__siftExitPiPIfActive && window.__siftExitPiPIfActive();",
                    );
                }
            }
            self.site_strip_open = false;
            self.close_peek();
            self.close_all_popups();
            self.layout_webviews();
            self.push_chrome_state();
        }
    }

    fn close_tab(&mut self, tab_id: &str) {
        let Some(pos) = self.session.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let tab = self.session.tabs[pos].clone();
        if !tab.private && !tab.is_blank() {
            self.closed_tabs.push(ClosedTab {
                url: tab.url.clone(),
                title: tab.display_title(),
                space_id: tab.space_id.clone(),
                pinned: tab.pinned,
                pin_listed: tab.pin_listed,
                home_url: tab.home_url.clone(),
            });
            if self.closed_tabs.len() > 30 {
                self.closed_tabs.remove(0);
            }
        }
        self.tab_wvs.remove(tab_id);
        self.session
            .splits
            .retain(|s| s.left_id != tab_id && s.right_id != tab_id);
        self.session.tabs.remove(pos);
        self.recent_tab_ids.retain(|id| id != tab_id);

        let sid = tab.space_id;
        let remaining: Vec<String> = self
            .session
            .tabs
            .iter()
            .filter(|t| t.space_id == sid)
            .map(|t| t.id.clone())
            .collect();

        if remaining.is_empty() {
            if self.prefs.keep_window_after_last {
                let fresh = Tab::new(&sid, "", false);
                let fid = fresh.id.clone();
                self.session.tabs.push(fresh);
                self.session.active_tab_by_space.insert(sid, fid);
            }
        } else if self.active_tab_id().as_deref() == Some(tab_id) {
            let next_id = if self.prefs.close_goes_back {
                self.recent_tab_ids
                    .iter()
                    .find(|id| remaining.contains(id))
                    .cloned()
            } else {
                None
            }
            .unwrap_or_else(|| remaining[pos.min(remaining.len() - 1)].clone());
            self.session.active_tab_by_space.insert(sid, next_id);
        }

        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
    }

    fn reopen_closed_tab(&mut self) {
        let Some(closed) = self.closed_tabs.pop() else {
            return;
        };
        let tid = self.open_new_tab(&closed.url, Some(&closed.space_id), false, true);
        if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tid) {
            t.pinned = closed.pinned;
            t.pin_listed = closed.pin_listed;
            t.home_url = closed.home_url;
        }
        self.push_chrome_state();
    }

    fn toggle_split_with(&mut self, target_id: &str) {
        let Some(aid) = self.active_tab_id() else { return };
        if aid == target_id {
            return;
        }
        let sid = self.active_space_id();
        if let Some(idx) = self
            .session
            .splits
            .iter()
            .position(|s| s.space_id == sid && (s.left_id == aid || s.right_id == aid))
        {
            self.session.splits.remove(idx);
        } else {
            self.session.splits.push(SplitPair {
                id: Uuid::new_v4().to_string(),
                space_id: sid,
                left_id: aid,
                right_id: target_id.to_string(),
                ratio: 0.5,
            });
        }
        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
    }

    fn split_current_with_url(&mut self, url: &str) {
        let right_id = self.open_new_tab(url, None, false, false);
        self.toggle_split_with(&right_id);
    }

    /// The "Add to Sift" button on a Web Store page. The ID comes from the
    /// webview's real address, never from the page's message.
    fn confirm_store_install(&mut self, tab_id: &str) {
        let Some(url) = self.tab_wvs.get(tab_id).and_then(|wv| wv.url().ok()) else {
            return;
        };
        if !url.starts_with("https://chromewebstore.google.com/detail/") {
            return;
        }
        let Some(ext_id) = parse_store_extension_id(&url) else {
            return;
        };
        store::log_line(&format!("Add to Sift clicked for {ext_id}"));
        self.pending_store_install = Some((tab_id.to_string(), ext_id));
        self.open_overlay("confirmInstall", &url, false);
    }

    fn start_store_install(&mut self) {
        let Some((tab_id, ext_id)) = self.pending_store_install.take() else {
            return;
        };
        self.close_overlay();
        self.store_install_tab = Some(tab_id);
        self.report_store_install("Downloading\u{2026}");
        // Google only serves builds that support the version we report.
        let engine = wry::webview_version().unwrap_or_else(|_| "131.0.6778.204".into());
        install_extension_from_store_async(
            ext_id,
            engine,
            store::data_dir().join("extensions"),
            self.proxy.clone(),
        );
    }

    /// Toasts sit underneath web pages, so progress also goes on the
    /// "Add to Sift" button that started the install.
    fn report_store_install(&self, text: &str) {
        store::log_line(&format!("Extension install: {text}"));
        self.show_toast(text);
        let Some(wv) = self.store_install_tab.as_ref().and_then(|id| self.tab_wvs.get(id)) else {
            return;
        };
        let lit = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
        let _ = wv.evaluate_script(&format!(
            "{{const b=document.getElementById('sift-add-extension');if(b)b.textContent={lit};}}"
        ));
    }

    fn open_peek(&mut self, url: &str) {
        self.close_peek();
        if !self.prefs.peeks_links {
            self.open_new_tab(url, None, false, true);
            return;
        }
        self.peek_url = Some(url.to_string());
        if let Some(aid) = self.active_tab_id() {
            self.peek_backdrop_snap = self
                .session
                .tabs
                .iter()
                .find(|t| t.id == aid)
                .and_then(|t| t.preview_data.clone());
            if self.tab_wvs.contains_key(&aid) {
                let seq = self.next_preview_seq(PendingPreview::PeekBackdrop);
                if let Some(wv) = self.tab_wvs.get(&aid) {
                    capture_preview_async(
                        wv,
                        self.proxy.clone(),
                        PreviewPurpose::OverlayBackdrop(seq),
                    );
                }
            }
        }
        if let Some(snap) = &self.peek_backdrop_snap {
            let lit = serde_json::to_string(snap).unwrap_or_else(|_| "\"\"".into());
            let _ = self
                .chrome_wv
                .evaluate_script(&format!("window.__setPeekBackdrop && window.__setPeekBackdrop({lit});"));
        }

        let (cx, cy, cw, ch) = self.card_logical_rect();
        let pw = (cw * 0.82).max(240.0);
        let px = cx + (cw - pw) * 0.5;
        let py = cy + 14.0 + 36.0;
        let ph = (ch - 72.0).max(180.0);
        let proxy_nw = self.proxy.clone();
        let filter_peek = self.filter_ctx.clone();
        let sid = self.active_space_id();
        let private = self.active_tab().is_some_and(|t| t.private);
        let profile_name = if private {
            PRIVATE_PROFILE.to_string()
        } else {
            let space_profile = self
                .session
                .spaces
                .iter()
                .find(|s| s.id == sid)
                .map(|s| s.profile_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| self.session.active_profile_id.clone());
            self.profile_by_id(&space_profile).webview_profile_name()
        };
        if let Ok(pwv) = WebViewBuilder::new()
            .with_environment(self.env.clone())
            .with_bounds(Self::make_rect(px, py, pw, ph))
            .with_theme(self.wry_theme())
            .with_devtools(true)
            .with_default_context_menus(false)
            .with_browser_accelerator_keys(false)
            .with_url(url)
            .with_initialization_script(scripts::SMOOTH_SCROLL_JS)
            .with_incognito(private)
            .with_profile_name(&profile_name)
            .with_navigation_handler(move |u| {
                if let Ok(mut ctx) = filter_peek.write() {
                    ctx.tab_urls.insert(PEEK_ID.into(), u);
                }
                true
            })
            .with_new_window_req_handler(move |u, _| {
                let _ = proxy_nw.send_event(EngineEvent::OpenLinkInTab {
                    url: u,
                    space_id: sid.clone(),
                    background: false,
                });
                NewWindowResponse::Deny
            })
            .build_as_child(&self.main_window)
        {
            if let Ok(mut ctx) = self.filter_ctx.write() {
                ctx.tab_urls.insert(PEEK_ID.into(), url.to_string());
            }
            attach_tab_com_hooks(PEEK_ID.into(), &pwv, &self.env, self.filter_ctx.clone(), self.proxy.clone());
            let look = if self.effective_dark() { Look::Dark } else { Look::Light };
            set_preferred_color_scheme(&pwv, look);
            self.sync_extensions(&pwv, private);
            self.peek_wv = Some(pwv);
        }
        self.layout_webviews();
        self.push_chrome_state();
    }

    /// Shows a sign-in or extension popup in its own slot, leaving the opener tab visible.
    fn show_popup(&mut self, url: String, width: f64, height: f64, x: Option<f64>, y: Option<f64>) {
        let Some(popup) = PENDING_POPUP.with(|p| p.borrow_mut().take()) else { return };
        if let Some(prev) = self.popup_wv.take() {
            let _ = prev.set_visible(false);
            self.popup_stack.push(StackedPopup {
                webview: prev,
                width: self.popup_width,
                height: self.popup_height,
                pos: self.popup_pos,
            });
        }
        let look = if self.effective_dark() { Look::Dark } else { Look::Light };
        let dark = self.effective_dark();
        let _ = popup.set_background_color(if dark { (15, 15, 18, 255) } else { (255, 255, 255, 255) });
        set_preferred_color_scheme(&popup, look);
        self.popup_width = width;
        self.popup_height = height;
        self.popup_pos = match (x, y) {
            (Some(px), Some(py)) => Some((px, py)),
            _ => None,
        };
        self.popup_private = self.active_tab().is_some_and(|t| t.private);
        self.popup_drag = None;
        if let Ok(mut ctx) = self.filter_ctx.write() {
            ctx.tab_urls.insert(POPUP_ID.into(), url);
        }
        self.sync_extensions(&popup, self.popup_private);
        self.popup_wv = Some(popup);
        self.layout_webviews();
        if let Some(popup) = &self.popup_wv {
            let _ = popup.focus();
        }
    }

    fn close_popup(&mut self) {
        if self.popup_wv.is_none() && self.popup_stack.is_empty() {
            return;
        }
        self.popup_wv = None;
        self.popup_drag = None;
        if let Some(prev) = self.popup_stack.pop() {
            self.popup_width = prev.width;
            self.popup_height = prev.height;
            self.popup_pos = prev.pos;
            self.popup_wv = Some(prev.webview);
        } else {
            self.popup_pos = None;
            if let Ok(mut ctx) = self.filter_ctx.write() {
                ctx.tab_urls.remove(POPUP_ID);
            }
        }
        self.layout_webviews();
        if let Some(popup) = &self.popup_wv {
            let _ = popup.focus();
        } else if let Some(aid) = self.active_tab_id() {
            if let Some(wv) = self.tab_wvs.get(&aid) {
                let _ = wv.focus();
            }
        }
    }

    fn close_all_popups(&mut self) {
        if self.popup_wv.is_none() && self.popup_stack.is_empty() {
            return;
        }
        self.popup_wv = None;
        self.popup_stack.clear();
        self.popup_pos = None;
        self.popup_drag = None;
        if let Ok(mut ctx) = self.filter_ctx.write() {
            ctx.tab_urls.remove(POPUP_ID);
        }
        self.layout_webviews();
    }

    fn open_extension_action_popup(&mut self, url: &str) {
        self.close_all_popups();
        let private = self.active_tab().is_some_and(|t| t.private);
        let profile_name = if private {
            PRIVATE_PROFILE.to_string()
        } else {
            let space_profile = self
                .session
                .spaces
                .iter()
                .find(|s| s.id == self.active_space_id())
                .map(|s| s.profile_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| self.session.active_profile_id.clone());
            self.profile_by_id(&space_profile).webview_profile_name()
        };
        let host = PopupHost {
            window: self.main_window.hwnd(),
            private,
            profile_name: profile_name.clone(),
            space_id: self.active_space_id(),
            filter_ctx: self.filter_ctx.clone(),
            proxy: self.proxy.clone(),
        };
        let (width, height) = clamp_popup_size(
            None,
            None,
            DEFAULT_EXTENSION_WIDTH,
            DEFAULT_EXTENSION_HEIGHT,
        );
        if build_popup(
            &host,
            self.env.clone(),
            url,
            Some(width),
            Some(height),
            None,
            None,
            true,
        )
        .is_some()
        {
            self.show_popup(url.to_string(), width, height, None, None);
        } else {
            self.show_toast("Could not open the extension popup");
        }
    }

    fn close_peek(&mut self) {
        if self.peek_wv.is_some() || self.peek_url.is_some() {
            self.peek_wv = None;
            self.peek_url = None;
            self.peek_backdrop_snap = None;
            let _ = self
                .chrome_wv
                .evaluate_script("window.__setPeekBackdrop && window.__setPeekBackdrop(null);");
            self.layout_webviews();
            self.push_chrome_state();
        }
    }

    fn open_overlay(&mut self, mode: &str, initial_text: &str, force_new_tab: bool) {
        self.open_overlay_with_target(mode, initial_text, force_new_tab, None);
    }

    fn open_overlay_with_target(
        &mut self,
        mode: &str,
        initial_text: &str,
        force_new_tab: bool,
        target_tab_id: Option<String>,
    ) {
        self.page_ctx_open = false;
        self.overlay_mode = Some(mode.to_string());
        self.overlay_initial_text = initial_text.to_string();
        self.overlay_force_new_tab = force_new_tab;
        self.overlay_target_tab_id = target_tab_id;
        self.overlay_backdrop_snap = self.active_tab().and_then(|t| t.preview_data.clone());

        let seq = self.next_preview_seq(PendingPreview::OverlayBackdrop);
        self.overlay_seq = seq;
        if let Some(aid) = self.active_tab_id() {
            if let Some(wv) = self.tab_wvs.get(&aid) {
                capture_preview_async(wv, self.proxy.clone(), PreviewPurpose::OverlayBackdrop(seq));
            }
        }

        self.layout_webviews();
        self.push_overlay_state();
        let _ = self.chrome_wv.focus();
    }

    fn close_overlay(&mut self) {
        if self.overlay_mode.is_none() {
            return;
        }
        self.overlay_mode = None;
        self.overlay_target_tab_id = None;
        self.overlay_backdrop_snap = None;
        self.push_overlay_state();
        self.layout_webviews();
        if let Some(popup) = &self.popup_wv {
            let _ = popup.focus();
            return;
        }
        if let Some(pwv) = &self.peek_wv {
            let _ = pwv.focus();
            return;
        }
        if let Some(aid) = self.active_tab_id() {
            if let Some(wv) = self.tab_wvs.get(&aid) {
                let _ = wv.focus();
                return;
            }
        }
        let _ = self.chrome_wv.focus();
    }

    fn build_workspace_extras(&self) -> Value {
        let total_mem: f64 = self.session.tabs.iter().filter_map(|t| t.memory_mb).sum();
        json!({
            "history": self.history,
            "archivedTabs": self.session.archived_tabs,
            "extensions": self.extensions.iter().filter(|e| !e.removed).collect::<Vec<_>>(),
            "profiles": self.session.profiles,
            "activeProfileId": self.active_profile_id(),
            "browserSources": self.browser_sources,
            "isDefaultBrowser": store::is_default_browser(),
            "gpuRestartNeeded": self.gpu_restart_needed,
            "totalMemoryMb": total_mem,
            "dataDir": store::data_dir().to_string_lossy(),
        })
    }

    fn push_chrome_state(&self) {
        if !self.window_revealed {
            self.emit_chrome_state();
            return;
        }
        self.chrome_dirty.set(true);
        if self.chrome_scheduled.replace(true) {
            return;
        }
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(32));
            let _ = proxy.send_event(EngineEvent::FlushChrome);
        });
    }

    fn flush_chrome_state(&self) {
        self.chrome_scheduled.set(false);
        if self.chrome_dirty.replace(false) {
            self.emit_chrome_state();
        }
    }

    fn emit_chrome_state(&self) {
        let internal = if self.active_tab().is_some_and(|t| t.is_internal()) {
            Some(self.build_workspace_extras())
        } else {
            None
        };
        let payload = json!({
            "effectiveDark": self.effective_dark(),
            "fullscreen": self.fullscreen,
            "prefs": self.prefs,
            "spaces": self.session.spaces,
            "activeSpaceId": self.active_space_id(),
            "tabs": self.session.tabs,
            "activeTabId": self.active_tab_id(),
            "pinFolders": self.session.pin_folders,
            "tabGroups": self.session.tab_groups,
            "splits": self.session.splits,
            "bookmarks": self.bookmarks,
            "bookmarkFolders": self.bookmark_folders,
            "downloads": self.downloads,
            "homeTiles": self.session.home_tiles,
            "findOpen": self.find_open,
            "findCount": self.find_count,
            "peekUrl": self.peek_url,
            "siteStripOpen": self.site_strip_open,
            "morphOmniOpen": self.morph_omni_open,
            "morphOmniForceNewTab": self.overlay_force_new_tab,
            "morphOmniInitialText": self.overlay_initial_text,
            "internal": internal,
        });
        let _ = self
            .chrome_wv
            .evaluate_script(&format!("window.__setState && window.__setState({payload});"));
        if self.overlay_mode.is_some() {
            self.push_overlay_state();
        }
    }

    fn push_overlay_state(&self) {
        let active = self.active_tab();
        let host = active.and_then(|t| t.host());
        let hidden_rules = host
            .as_deref()
            .and_then(|h| self.hidden.get(h))
            .cloned()
            .unwrap_or_default();
        let site_css = host
            .as_deref()
            .and_then(|h| self.site_styles.get(h))
            .cloned()
            .unwrap_or_default();

        let space_id = self.active_space_id();
        let mut switcher_tabs: Vec<Value> = self
            .recent_tab_ids
            .iter()
            .filter_map(|id| self.session.tabs.iter().find(|t| &t.id == id && t.space_id == space_id))
            .map(|t| {
                json!({
                    "id": t.id,
                    "title": t.display_title(),
                    "url": t.url,
                    "pinned": t.pinned,
                    "preview": t.preview_data,
                })
            })
            .collect();
        for t in &self.session.tabs {
            if t.space_id == space_id
                && !switcher_tabs
                    .iter()
                    .any(|x| x.get("id").and_then(|v| v.as_str()) == Some(&t.id))
            {
                switcher_tabs.push(json!({
                    "id": t.id,
                    "title": t.display_title(),
                    "url": t.url,
                    "pinned": t.pinned,
                    "preview": t.preview_data,
                }));
            }
        }
        if self.prefs.switcher_leaves_out_pins {
            switcher_tabs.retain(|t| t.get("pinned").and_then(|v| v.as_bool()) != Some(true));
        }

        let total_mem: f64 = self.session.tabs.iter().filter_map(|t| t.memory_mb).sum();

        let payload = json!({
            "mode": self.overlay_mode,
            "initialText": self.overlay_initial_text,
            "forceNewTab": self.overlay_force_new_tab,
            "targetTabId": self.overlay_target_tab_id,
            "backdropSnap": self.overlay_backdrop_snap,
            "effectiveDark": self.effective_dark(),
            "prefs": self.prefs,
            "profiles": self.session.profiles,
            "activeProfileId": self.active_profile_id(),
            "spaces": self.session.spaces,
            "activeSpaceId": space_id,
            "activeTab": active,
            "currentHost": host,
            "hiddenRules": hidden_rules,
            "currentSiteCss": site_css,
            "bookmarks": self.bookmarks,
            "bookmarkFolders": self.bookmark_folders,
            "history": self.history,
            "downloads": self.downloads,
            "archivedTabs": self.session.archived_tabs,
            "switcherTabs": switcher_tabs,
            "extensions": self.extensions.iter().filter(|e| !e.removed).collect::<Vec<_>>(),
            "browserSources": self.browser_sources,
            "lastImportSummary": self.last_import_summary,
            "arcReport": self.arc_report,
            "isDefaultBrowser": store::is_default_browser(),
            "gpuRestartNeeded": self.gpu_restart_needed,
            "totalMemoryMb": total_mem,
            "dataDir": store::data_dir().to_string_lossy(),
        });
        let _ = self
            .chrome_wv
            .evaluate_script(&format!("window.__setOverlay && window.__setOverlay({payload});"));
    }

    fn show_toast(&self, msg: &str) {
        let lit = serde_json::to_string(msg).unwrap_or_else(|_| "\"\"".into());
        let _ = self
            .chrome_wv
            .evaluate_script(&format!("window.__showToast && window.__showToast({lit});"));
    }

    fn capture_active_png(&mut self) {
        if let Some(tab) = self.active_tab().cloned() {
            if let Some(wv) = self.tab_wvs.get(&tab.id) {
                capture_preview_async(
                    wv,
                    self.proxy.clone(),
                    PreviewPurpose::SaveCapture {
                        title: tab.display_title(),
                    },
                );
                return;
            }
        }
        self.show_toast("Open a page first to capture PNG");
    }

    fn translate_active_page(&mut self) {
        if let Some(tab) = self.active_tab().cloned() {
            if !tab.is_blank() && tab.url.starts_with("http") {
                let tl = if self.prefs.translate_lang.is_empty() {
                    "en"
                } else {
                    self.prefs.translate_lang.as_str()
                };
                let encoded: String =
                    url::form_urlencoded::byte_serialize(tab.url.as_bytes()).collect();
                let tl_enc: String = url::form_urlencoded::byte_serialize(tl.as_bytes()).collect();
                let tr = format!(
                    "https://translate.google.com/translate?sl=auto&tl={tl_enc}&u={encoded}"
                );
                self.navigate_tab(&tab.id, &tr);
            }
        }
    }

    fn handle_vk_accelerator(&mut self, vk: u16, ctrl: bool, shift: bool, alt: bool) {
        if vk == 0x1B && !ctrl && !shift && !alt {
            self.handle_escape();
            return;
        }
        if vk == 0x7A && !ctrl && !shift && !alt {
            // F11 Fullscreen
            self.fullscreen = !self.fullscreen;
            self.main_window.set_fullscreen(if self.fullscreen {
                Some(tao::window::Fullscreen::Borderless(None))
            } else {
                None
            });
            self.layout_webviews();
            self.push_chrome_state();
            return;
        }
        if vk == 0x7B && !ctrl && !shift && !alt {
            // F12: developer tools for the current page, or Sift's UI without one.
            match self.active_tab_id().and_then(|id| self.tab_wvs.get(&id)) {
                Some(wv) => wv.open_devtools(),
                None => self.chrome_wv.open_devtools(),
            }
            return;
        }
        if vk == 0x74 && !alt {
            self.handle_shortcut("r", false, false);
            return;
        }
        if alt && !ctrl && !shift {
            if vk == 0x25 {
                self.handle_shortcut("[", false, false);
            } else if vk == 0x27 {
                self.handle_shortcut("]", false, false);
            }
            return;
        }
        if ctrl && !alt {
            match vk {
                0x09 => self.handle_shortcut("ctrl_tab", shift, false),
                0x31..=0x39 if !shift => {
                    let s = char::from(vk as u8).to_string();
                    self.handle_shortcut(&s, false, false);
                }
                0x30 | 0x60 => self.handle_shortcut("0", false, false),
                0xBB | 0x6B => self.handle_shortcut("=", false, false),
                0xBD | 0x6D => self.handle_shortcut("-", false, false),
                0xBC => self.handle_shortcut(",", false, false),
                0xDB => self.handle_shortcut("[", false, false),
                0xDD => self.handle_shortcut("]", false, false),
                0xBF => {
                    self.open_internal_tab("sift://settings");
                }
                0x41..=0x5A => {
                    let k = char::from((vk as u8) + 32).to_string();
                    self.handle_shortcut(&k, shift, false);
                }
                _ => {}
            }
        }
    }

    fn handle_escape(&mut self) {
        if self.page_ctx_open {
            self.page_ctx_open = false;
            let _ = self.chrome_wv.evaluate_script("window.hideCtx && window.hideCtx();");
            self.layout_webviews();
            return;
        }
        if self.morph_omni_open {
            self.close_morph_omni();
            return;
        }
        if self.site_strip_open {
            self.site_strip_open = false;
            self.layout_webviews();
            self.push_chrome_state();
            return;
        }
        if self.overlay_mode.is_some() {
            self.close_overlay();
            return;
        }
        if self.popup_wv.is_some() {
            self.close_popup();
            return;
        }
        if self.peek_wv.is_some() {
            self.close_peek();
            return;
        }
        if self.find_open {
            self.close_find();
            return;
        }
        if self.prefs.escape_stops {
            if let Some(t) = self.active_tab() {
                if t.loading {
                    if let Some(wv) = self.tab_wvs.get(&t.id) {
                        stop_loading(wv);
                    }
                }
            }
        }
    }

    fn close_find(&mut self) {
        if !self.find_open {
            return;
        }
        self.find_open = false;
        self.find_count = 0;
        if let Some(aid) = self.active_tab_id() {
            if let Some(wv) = self.tab_wvs.get(&aid) {
                let _ = wv.evaluate_script("window.__siftFind && window.__siftFind('', false);");
                let _ = wv.focus();
            }
        }
        self.layout_webviews();
        self.push_chrome_state();
    }

    fn open_morph_omni(&mut self, initial_text: &str, force_new_tab: bool) {
        if self.active_tab().is_some_and(|t| t.is_blank()) {
            self.morph_omni_open = false;
            self.morph_snap_ready = false;
            self.push_chrome_state();
            let _ = self
                .chrome_wv
                .evaluate_script("const hi=document.getElementById('home-input');if(hi){hi.focus();}");
            let _ = self.chrome_wv.focus();
            return;
        }
        self.morph_omni_open = true;
        self.morph_snap_ready = false;
        self.overlay_force_new_tab = force_new_tab;
        self.overlay_initial_text = initial_text.to_string();
        if let Some(aid) = self.active_tab_id() {
            let is_web = self
                .session
                .tabs
                .iter()
                .find(|t| t.id == aid)
                .is_some_and(|t| !t.is_blank() && !t.is_internal());
            if is_web {
                if let Some(snap) = self
                    .session
                    .tabs
                    .iter()
                    .find(|t| t.id == aid)
                    .and_then(|t| t.preview_data.clone())
                {
                    let lit = serde_json::to_string(&snap).unwrap_or_else(|_| "\"\"".into());
                    let _ = self
                        .chrome_wv
                        .evaluate_script(&format!("window.__setPeekBackdrop && window.__setPeekBackdrop({lit});"));
                    self.morph_snap_ready = true;
                }
                if self.tab_wvs.contains_key(&aid) {
                    let seq = self.next_preview_seq(PendingPreview::MorphBackdrop);
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        capture_preview_async(
                            wv,
                            self.proxy.clone(),
                            PreviewPurpose::OverlayBackdrop(seq),
                        );
                    }
                }
            }
        }
        self.layout_webviews();
        self.push_chrome_state();
        let _ = self.chrome_wv.focus();
    }

    fn close_morph_omni(&mut self) {
        if self.morph_omni_open {
            self.morph_omni_open = false;
            self.morph_snap_ready = false;
            if self.peek_wv.is_none() && !self.page_ctx_open {
                let _ = self
                    .chrome_wv
                    .evaluate_script("window.__setPeekBackdrop && window.__setPeekBackdrop(null);");
            }
            self.layout_webviews();
            self.push_chrome_state();
        }
    }

    fn handle_shortcut(&mut self, key: &str, shift: bool, alt: bool) {
        match (key, shift, alt) {
            ("l", false, false) => {
                let url = self.active_tab().map(|t| t.url.clone()).unwrap_or_default();
                self.open_morph_omni(&url, false);
            }
            ("k", false, false) => self.open_morph_omni("", false),
            ("t", false, false) => {
                if self.prefs.floating_new_tab
                    && !self.active_tab().map(|t| t.is_blank()).unwrap_or(false)
                {
                    self.open_morph_omni("", true);
                } else {
                    self.open_new_tab("", None, false, true);
                }
            }
            ("t", true, false) => self.reopen_closed_tab(),
            ("n", true, false) => {
                self.open_new_tab("", None, true, true);
            }
            ("w", false, false) => {
                if self.overlay_mode.is_some() {
                    self.close_overlay();
                } else if self.popup_wv.is_some() {
                    self.close_popup();
                } else if self.peek_wv.is_some() {
                    self.close_peek();
                } else if let Some(aid) = self.active_tab_id() {
                    self.close_tab(&aid);
                }
            }
            ("s", false, false) => self.toggle_sidebar_animated(),
            ("s", true, false) => self.capture_active_png(),
            (",", false, false) => self.open_internal_tab("sift://settings"),
            ("y", false, false) => self.open_internal_tab("sift://history"),
            ("j", true, false) | ("j", false, false) => self.open_internal_tab("sift://downloads"),
            ("o", true, false) => self.open_internal_tab("sift://bookmarks"),
            ("o", false, false) => {
                if let Some(u) = self.peek_url.clone() {
                    self.close_peek();
                    self.open_new_tab(&u, None, false, true);
                }
            }
            ("f", false, false) => {
                self.find_open = !self.find_open;
                if self.find_open {
                    self.layout_webviews();
                    self.push_chrome_state();
                    let _ = self.chrome_wv.focus();
                } else {
                    self.close_find();
                }
            }
            ("b", true, false) | ("d", false, false) => self.bookmark_active_tab(),
            ("b", false, false) => {
                self.prefs.bookmarks_bar = !self.prefs.bookmarks_bar;
                self.layout_webviews();
                self.push_chrome_state();
                self.save_all();
            }
            ("c", true, false) => {
                if let Some(t) = self.active_tab() {
                    let clean = strip_click_ids(&t.url);
                    copy_to_clipboard(HWND(self.main_window.hwnd() as _), &clean);
                    self.show_toast("Copied clean address");
                }
            }
            ("p", true, false) => {
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        let _ = wv.evaluate_script("window.__siftPiPToggle && window.__siftPiPToggle();");
                    }
                }
            }
            ("r", false, false) => {
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        reload(wv);
                    }
                }
            }
            ("r", true, false) => {
                let dark = match self.prefs.reader_look {
                    Look::Light => false,
                    Look::Dark => true,
                    Look::System => self.effective_dark(),
                };
                if let Some(t) = self.active_tab_mut() {
                    t.reader_mode = !t.reader_mode;
                }
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        let _ = wv.evaluate_script(&format!(
                            "window.__siftReaderToggle && window.__siftReaderToggle({dark});"
                        ));
                    }
                }
                self.push_chrome_state();
            }
            ("h", true, false) => {
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        let _ = wv.evaluate_script("window.__officeVeil && window.__officeVeil.on();");
                        self.show_toast("Click any element to hide it (Up/Down container, Esc done)");
                    }
                }
            }
            ("u", true, false) => self.open_overlay("hiddenList", "", false),
            ("d", true, false) => {
                if let Some(host) = self.active_tab().and_then(|t| t.host()) {
                    let cur = self.is_dusk_active(Some(&host));
                    self.prefs.dusk_sites.insert(host, !cur);
                    self.save_all();
                    if let Some(aid) = self.active_tab_id() {
                        if let Some(wv) = self.tab_wvs.get(&aid) {
                            reload(wv);
                        }
                    }
                }
            }
            ("d", true, true) => {
                self.prefs.dusk_paused_everywhere = !self.prefs.dusk_paused_everywhere;
                self.show_toast(if self.prefs.dusk_paused_everywhere {
                    "Dusk paused everywhere"
                } else {
                    "Dusk resumed"
                });
                self.save_all();
            }
            ("n", false, true) => self.split_current_with_url(""),
            ("[", false, false) => {
                if let Some(tab) = self.active_tab().cloned() {
                    if !tab.can_go_back && self.prefs.swipe_back_closes_tab {
                        if let Some(opener) = tab.opener_id.clone() {
                            if self.session.tabs.iter().any(|t| t.id == opener) {
                                self.close_tab(&tab.id);
                                self.select_tab(&opener);
                                return;
                            }
                        }
                    }
                    if let Some(wv) = self.tab_wvs.get(&tab.id) {
                        go_back(wv);
                    }
                }
            }
            ("]", false, false) => {
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        go_forward(wv);
                    }
                }
            }
            ("=", false, false) => self.step_zoom(0.1),
            ("-", false, false) => self.step_zoom(-0.1),
            ("0", false, false) => self.set_active_zoom(1.0),
            ("i", true, true) => {}
            ("ctrl_tab", _, _) => self.open_overlay("switcher", "", false),
            (d, false, false)
                if d.len() == 1 && ('1'..='9').contains(&d.chars().next().unwrap()) =>
            {
                let idx = (d.chars().next().unwrap() as usize) - ('1' as usize);
                if self.prefs.uses_spaces && self.prefs.spaces_on_command {
                    if let Some(sp) = self.session.spaces.get(idx).cloned() {
                        self.switch_space(&sp.id);
                    }
                } else {
                    let sid = self.active_space_id();
                    let space_tabs: Vec<String> = self
                        .session
                        .tabs
                        .iter()
                        .filter(|t| t.space_id == sid)
                        .map(|t| t.id.clone())
                        .collect();
                    let target = if idx == 8 {
                        space_tabs.last().cloned()
                    } else {
                        space_tabs.get(idx).cloned()
                    };
                    if let Some(tid) = target {
                        self.select_tab(&tid);
                    }
                }
            }
            _ => {}
        }
    }

    fn step_zoom(&mut self, delta: f64) {
        let cur = self.active_tab().map(|t| t.zoom).unwrap_or(1.0);
        self.set_active_zoom((cur + delta).clamp(0.5, 3.0));
    }

    fn set_active_zoom(&mut self, z: f64) {
        let host = self.active_tab().and_then(|t| t.host());
        if let Some(t) = self.active_tab_mut() {
            t.zoom = z;
            let tid = t.id.clone();
            if let Some(wv) = self.tab_wvs.get(&tid) {
                set_zoom(wv, z);
            }
        }
        if let Some(h) = host {
            if (z - 1.0).abs() < 0.01 {
                self.prefs.site_zooms.remove(&h);
            } else {
                self.prefs.site_zooms.insert(h, z);
            }
        }
        self.push_chrome_state();
        self.save_all();
    }

    fn bookmark_active_tab(&mut self) {
        let Some(tab) = self.active_tab().cloned() else { return };
        if tab.is_blank() || tab.is_internal() {
            return;
        }
        if let Some(pos) = self.bookmarks.iter().position(|b| b.url == tab.url) {
            self.bookmarks.remove(pos);
            self.show_toast("Removed bookmark");
        } else {
            self.add_bookmark_entry(tab.display_title(), tab.url, DEFAULT_BOOKMARK_FOLDER);
            self.reveal_bookmarks_bar();
            self.show_toast("Bookmarked");
        }
        self.push_chrome_state();
        self.save_all();
    }

    fn reveal_bookmarks_bar(&mut self) {
        if !self.prefs.bookmarks_bar {
            self.prefs.bookmarks_bar = true;
            self.layout_webviews();
        }
    }

    fn ensure_bookmark_folder(&mut self, name: &str) -> String {
        let folder = normalize_bookmark_folder(name);
        if !self.bookmark_folders.iter().any(|f| f == &folder) {
            self.bookmark_folders.push(folder.clone());
        }
        folder
    }

    fn add_bookmark_entry(&mut self, title: String, url: String, folder: &str) {
        let folder = self.ensure_bookmark_folder(folder);
        let title = if title.trim().is_empty() {
            url.clone()
        } else {
            title.trim().to_string()
        };
        if let Some(existing) = self.bookmarks.iter_mut().find(|b| b.url == url) {
            existing.title = title;
            existing.folder = folder;
            return;
        }
        self.bookmarks.insert(
            0,
            Bookmark {
                id: Uuid::new_v4().to_string(),
                title,
                url,
                folder,
                created_at: Utc::now(),
            },
        );
    }

    fn normalize_bookmark_url(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let with_scheme = if trimmed.contains("://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        url::Url::parse(&with_scheme)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.to_string())
    }

    fn handle_popup_ipc(&mut self, raw: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(raw) else { return };
        match msg.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "siftPopupClose" => self.close_popup(),
            "siftPopupDrag" => {
                let phase = msg.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                let x = msg.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = msg.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                match phase {
                    "start" => {
                        let card = self.card_logical_rect();
                        let (px, py, _, _) = place_popup(
                            card,
                            (self.popup_width, self.popup_height),
                            self.popup_pos,
                        );
                        self.popup_pos = Some((px, py));
                        self.popup_drag = Some((x, y, px, py));
                    }
                    "move" => {
                        if let Some((sx, sy, ox, oy)) = self.popup_drag {
                            self.popup_pos = Some((ox + (x - sx), oy + (y - sy)));
                            self.layout_webviews();
                        }
                    }
                    "end" => self.popup_drag = None,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn switch_space(&mut self, space_id: &str) {
        if !self.session.spaces.iter().any(|s| s.id == space_id) {
            return;
        }
        self.session.active_space_id = space_id.to_string();
        if !self.session.tabs.iter().any(|t| t.space_id == space_id) {
            let fresh = Tab::new(space_id, "", false);
            let fid = fresh.id.clone();
            self.session.tabs.push(fresh);
            self.session
                .active_tab_by_space
                .insert(space_id.to_string(), fid);
        }
        self.close_peek();
        self.close_all_popups();
        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
    }

    fn push_suggestions(&self, target: &str, sugs: &[Suggestion]) {
        let json_sugs = serde_json::to_string(sugs).unwrap_or_else(|_| "[]".into());
        let fn_name = if target == "overlay" {
            "__setOverlaySuggestions"
        } else {
            "__setHomeSuggestions"
        };
        let _ = self
            .chrome_wv
            .evaluate_script(&format!("window.{fn_name} && window.{fn_name}({json_sugs});"));
    }

    fn handle_ui_action(&mut self, msg: Value) {
        let action = msg.get("action").and_then(|v| v.as_str()).unwrap_or("");
        match action {
            "chromeReady" => {
                if !self.prefs.welcomed {
                    self.open_internal_tab("sift://welcome");
                }
                self.emit_chrome_state();
                self.layout_webviews();
                let proxy_trim = self.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1200));
                    let _ = proxy_trim.send_event(EngineEvent::WakeTick);
                });
                for f in &self.session.pin_folders {
                    if let Some(feed) = &f.feed_url {
                        fetch_rss_feed_async(f.id.clone(), feed.clone(), self.proxy.clone());
                    }
                }
            }
            "firstPaintReady" => {
                self.reveal_window_once();
            }
            "finishWelcome" => {
                self.prefs.welcomed = true;
                self.prefs.onboard_rev = crate::prefs::CURRENT_ONBOARD_REV;
                self.close_overlay();
                let welcome_ids: Vec<String> = self
                    .session
                    .tabs
                    .iter()
                    .filter(|t| t.url.starts_with("sift://welcome"))
                    .map(|t| t.id.clone())
                    .collect();
                for wid in welcome_ids {
                    self.navigate_tab(&wid, "");
                }
                self.push_chrome_state();
                self.save_all();
            }
            "setupLikeArc" => {
                self.arc_undo_snapshot = Some(self.prefs.clone());
                self.prefs.set_up_like_arc();
                self.arc_report = Some(
                    "Sidebar · Spaces · Address bar · Floating Command Bar · Link Peek".into(),
                );
                self.layout_webviews();
                self.push_chrome_state();
                self.save_all();
                self.show_toast("Applied Arc-style layout");
            }
            "undoArcSetup" => {
                if let Some(prev) = self.arc_undo_snapshot.take() {
                    self.prefs = prev;
                    self.arc_report = None;
                    self.layout_webviews();
                    self.push_chrome_state();
                    self.save_all();
                    self.show_toast("Undid Arc preset");
                }
            }
            "setupMinimal" => {
                self.prefs.set_up_minimal();
                self.prefs.welcomed = true;
                self.prefs.onboard_rev = crate::prefs::CURRENT_ONBOARD_REV;
                let welcome_ids: Vec<String> = self
                    .session
                    .tabs
                    .iter()
                    .filter(|t| t.url.starts_with("sift://welcome"))
                    .map(|t| t.id.clone())
                    .collect();
                for wid in welcome_ids {
                    self.navigate_tab(&wid, "");
                }
                self.layout_webviews();
                self.push_chrome_state();
                self.save_all();
                self.show_toast("Applied minimal layout");
            }
            "closeOverlay" => self.close_overlay(),
            "openInternalTab" => {
                let url = msg.get("url").and_then(|v| v.as_str()).unwrap_or("sift://settings");
                if let Some(sec) = msg.get("section").and_then(|v| v.as_str()) {
                    let lit = serde_json::to_string(sec).unwrap_or_else(|_| "\"general\"".into());
                    let _ = self.chrome_wv.evaluate_script(&format!(
                        "window.__openSettingsPage && window.__openSettingsPage({lit});"
                    ));
                }
                self.open_internal_tab(url);
            }
            "toggleSiteStrip" => {
                self.site_strip_open = !self.site_strip_open;
                self.layout_webviews();
                self.push_chrome_state();
            }
            "openMorphOmni" => {
                let text = msg.get("initialText").and_then(|v| v.as_str()).unwrap_or("");
                let fnt = msg.get("forceNewTab").and_then(|v| v.as_bool()).unwrap_or(false);
                self.open_morph_omni(text, fnt);
            }
            "closeMorphOmni" => self.close_morph_omni(),
            "toggleAlwaysTranslate" => {
                if let Some(host) = msg.get("host").and_then(|v| v.as_str()).map(normalize_host) {
                    if !host.is_empty() {
                        if let Some(p) = self.prefs.always_translate_hosts.iter().position(|h| h == &host) {
                            self.prefs.always_translate_hosts.remove(p);
                            self.show_toast("Stopped auto-translating site");
                        } else {
                            self.prefs.always_translate_hosts.push(host);
                            self.translate_active_page();
                            self.show_toast("Will translate this site automatically");
                        }
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "openOverlay" => {
                let mode = msg.get("mode").and_then(|v| v.as_str()).unwrap_or("omnibox");
                if matches!(mode, "welcome" | "settings" | "bookmarks" | "history" | "downloads" | "archive") {
                    self.open_internal_tab(&format!("sift://{mode}"));
                    return;
                }
                if mode == "siteCard" {
                    self.site_strip_open = !self.site_strip_open;
                    self.layout_webviews();
                    self.push_chrome_state();
                    return;
                }
                if mode == "omnibox" {
                    let initial = self.active_tab().map(|t| t.url.clone()).unwrap_or_default();
                    self.open_morph_omni(&initial, false);
                    return;
                }
                let initial = String::new();
                self.open_overlay(mode, &initial, false);
            }
            "confirmStoreInstall" => self.start_store_install(),
            "pageCtxReady" => {
                let seq = msg.get("seq").and_then(|v| v.as_u64());
                if seq.is_some() && seq == self.page_ctx_awaiting {
                    self.page_ctx_awaiting = None;
                    self.page_ctx_open = true;
                    self.layout_webviews();
                    let _ = self.chrome_wv.focus();
                }
            }
            "closePageCtx" => {
                self.page_ctx_awaiting = None;
                self.page_ctx_open = false;
                self.layout_webviews();
            }
            "editCommand" => {
                let cmd = msg.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                match msg.get("tabId").and_then(|v| v.as_str()) {
                    // A web page: bring it back from behind the menu first.
                    Some(id) => {
                        self.page_ctx_open = false;
                        self.layout_webviews();
                        if let Some(wv) = self.tab_wvs.get(id) {
                            let _ = wv.focus();
                            run_edit_command(wv, cmd);
                        }
                    }
                    // A text box in Sift's own UI.
                    None => {
                        let _ = self.chrome_wv.focus();
                        run_edit_command(&self.chrome_wv, cmd);
                    }
                }
            }
            "pageContextAction" => {
                self.page_ctx_open = false;
                let act = msg.get("act").and_then(|v| v.as_str()).unwrap_or("");
                let info = msg.get("info").cloned().unwrap_or(Value::Null);
                let href = info.get("href").and_then(|v| v.as_str()).unwrap_or("");
                let media_src = info.get("mediaSrc").and_then(|v| v.as_str()).unwrap_or("");
                let selection = info.get("selection").and_then(|v| v.as_str()).unwrap_or("");
                match act {
                    "back" => self.handle_shortcut("[", false, false),
                    "forward" => self.handle_shortcut("]", false, false),
                    "reload" => self.handle_shortcut("r", false, false),
                    "openNewTab" if !href.is_empty() => {
                        self.open_new_tab(href, None, false, true);
                    }
                    "openSplit" if !href.is_empty() => self.split_current_with_url(href),
                    "peekLink" if !href.is_empty() => {
                        self.open_peek(href);
                        return;
                    }
                    "copyHref" if !href.is_empty() => {
                        copy_to_clipboard(HWND(self.main_window.hwnd() as _), &strip_click_ids(href));
                        self.show_toast("Copied link address");
                    }
                    "openMedia" if !media_src.is_empty() => {
                        self.open_new_tab(media_src, None, false, true);
                    }
                    "copyMedia" if !media_src.is_empty() => {
                        copy_to_clipboard(HWND(self.main_window.hwnd() as _), media_src);
                        self.show_toast("Copied media address");
                    }
                    "searchSel" if !selection.is_empty() => {
                        if let Some(dest) = resolve_input(selection, &self.prefs, false) {
                            self.open_new_tab(&dest, None, false, true);
                        }
                    }
                    "bookmark" => self.bookmark_active_tab(),
                    "capturePage" => self.capture_active_png(),
                    "translatePage" => self.translate_active_page(),
                    "toggleReader" => self.handle_shortcut("r", true, false),
                    "hidePicker" => self.handle_shortcut("h", true, false),
                    "siteStyle" => {
                        self.layout_webviews();
                        self.open_overlay("siteStyle", "", false);
                        return;
                    }
                    _ => {}
                }
                self.layout_webviews();
            }
            "winMinimize" => {
                self.main_window.set_minimized(true);
                if self.prefs.low_memory_mode {
                    set_low_memory(&self.chrome_wv, true);
                    for wv in self.tab_wvs.values() {
                        set_low_memory(wv, true);
                    }
                    self.trim_ram_if_idle(true);
                }
            }
            "winMaximize" => {
                let cur = self.main_window.is_maximized();
                self.main_window.set_maximized(!cur);
            }
            "winClose" => {
                self.save_all();
                std::process::exit(0);
            }
            "dragWindow" => {
                let _ = self.main_window.drag_window();
            }
            "newTab" => {
                self.open_new_tab("", None, false, true);
            }
            "newTabUrl" => {
                if let Some(u) = msg.get("url").and_then(|v| v.as_str()) {
                    self.open_new_tab(u, None, false, true);
                }
            }
            "selectTab" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    self.select_tab(id);
                }
            }
            "closeTab" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    self.close_tab(id);
                }
            }
            "reopenClosedTab" => self.reopen_closed_tab(),
            "togglePin" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == id) {
                        t.pinned = !t.pinned;
                        if t.pinned && t.home_url.is_none() && !t.is_blank() {
                            t.home_url = Some(t.url.clone());
                        }
                        if !t.pinned {
                            t.folder_id = None;
                        }
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "duplicateTab" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter().find(|t| t.id == id).cloned() {
                        self.open_new_tab(&t.url, Some(&t.space_id), t.private, true);
                    }
                }
            }
            "splitWithTab" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    self.toggle_split_with(id);
                }
            }
            "swapSplit" => {
                let sid = self.active_space_id();
                if let Some(aid) = self.active_tab_id() {
                    if let Some(sp) = self
                        .session
                        .splits
                        .iter_mut()
                        .find(|s| s.space_id == sid && (s.left_id == aid || s.right_id == aid))
                    {
                        std::mem::swap(&mut sp.left_id, &mut sp.right_id);
                    }
                    self.layout_webviews();
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "equalizeSplit" => {
                let sid = self.active_space_id();
                if let Some(aid) = self.active_tab_id() {
                    if let Some(sp) = self
                        .session
                        .splits
                        .iter_mut()
                        .find(|s| s.space_id == sid && (s.left_id == aid || s.right_id == aid))
                    {
                        sp.ratio = 0.5;
                    }
                    self.layout_webviews();
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "separateSplit" => {
                let sid = self.active_space_id();
                if let Some(aid) = self.active_tab_id() {
                    self.session
                        .splits
                        .retain(|s| !(s.space_id == sid && (s.left_id == aid || s.right_id == aid)));
                    self.layout_webviews();
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "renameTabModal" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    let cur = self
                        .session
                        .tabs
                        .iter()
                        .find(|t| t.id == id)
                        .and_then(|t| t.custom_name.clone())
                        .unwrap_or_default();
                    self.open_overlay_with_target("renameTab", &cur, false, Some(id.to_string()));
                }
            }
            "setTabName" => {
                let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == id) {
                        t.custom_name = if name.is_empty() {
                            None
                        } else {
                            Some(name.to_string())
                        };
                    }
                    self.close_overlay();
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "reorderTab" => {
                if let (Some(from_id), Some(to_id)) = (
                    msg.get("fromId").and_then(|v| v.as_str()),
                    msg.get("toId").and_then(|v| v.as_str()),
                ) {
                    if let (Some(fi), Some(ti)) = (
                        self.session.tabs.iter().position(|t| t.id == from_id),
                        self.session.tabs.iter().position(|t| t.id == to_id),
                    ) {
                        let tab = self.session.tabs.remove(fi);
                        self.session.tabs.insert(ti, tab);
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "newFolderForTab" => {
                let tid = msg.get("tabId").and_then(|v| v.as_str()).map(ToString::to_string);
                self.open_overlay_with_target("addFolder", "", false, tid);
            }
            "createPinFolder" => {
                let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("Folder").trim();
                let feed = msg.get("feedUrl").and_then(|v| v.as_str()).unwrap_or("").trim();
                let fid = Uuid::new_v4().to_string();
                let feed_opt = if feed.starts_with("http") {
                    Some(feed.to_string())
                } else {
                    None
                };
                self.session.pin_folders.push(PinFolder {
                    id: fid.clone(),
                    space_id: self.active_space_id(),
                    name: if name.is_empty() { "Folder".into() } else { name.into() },
                    collapsed: false,
                    feed_url: feed_opt.clone(),
                    last_checked: 0,
                    feed_items: Vec::new(),
                });
                if let Some(tid) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tid) {
                        t.pinned = true;
                        t.pin_listed = true;
                        t.folder_id = Some(fid.clone());
                    }
                }
                if let Some(furl) = feed_opt {
                    fetch_rss_feed_async(fid, furl, self.proxy.clone());
                }
                self.close_overlay();
                self.push_chrome_state();
                self.save_all();
            }
            "togglePinFolder" => {
                if let Some(fid) = msg.get("folderId").and_then(|v| v.as_str()) {
                    if let Some(f) = self.session.pin_folders.iter_mut().find(|f| f.id == fid) {
                        f.collapsed = !f.collapsed;
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "refreshRss" => {
                if let Some(fid) = msg.get("folderId").and_then(|v| v.as_str()) {
                    if let Some(f) = self.session.pin_folders.iter().find(|f| f.id == fid) {
                        if let Some(u) = &f.feed_url {
                            fetch_rss_feed_async(fid.into(), u.clone(), self.proxy.clone());
                            self.show_toast("Refreshing RSS feed…");
                        }
                    }
                }
            }
            "deleteFolder" => {
                if let Some(fid) = msg.get("folderId").and_then(|v| v.as_str()) {
                    self.session.pin_folders.retain(|f| f.id != fid);
                    for t in &mut self.session.tabs {
                        if t.folder_id.as_deref() == Some(fid) {
                            t.folder_id = None;
                        }
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "moveTabToFolder" => {
                if let (Some(tid), Some(fid)) = (
                    msg.get("tabId").and_then(|v| v.as_str()),
                    msg.get("folderId").and_then(|v| v.as_str()),
                ) {
                    if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tid) {
                        t.pinned = true;
                        t.pin_listed = true;
                        t.folder_id = Some(fid.to_string());
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "groupTab" => {
                if let Some(tid) = msg.get("tabId").and_then(|v| v.as_str()) {
                    let already = self
                        .session
                        .tabs
                        .iter()
                        .find(|t| t.id == tid)
                        .and_then(|t| t.group_id.clone());
                    if already.is_some() {
                        if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tid) {
                            t.group_id = None;
                        }
                    } else {
                        let gid = Uuid::new_v4().to_string();
                        let col = (self.session.tab_groups.len() % 5) + 1;
                        let count = self.session.tab_groups.len() + 1;
                        self.session.tab_groups.push(TabGroup {
                            id: gid.clone(),
                            space_id: self.active_space_id(),
                            name: format!("Group {count}"),
                            colour: col,
                            collapsed: false,
                        });
                        if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tid) {
                            t.group_id = Some(gid);
                        }
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "moveTabToGroup" => {
                if let (Some(tid), Some(gid)) = (
                    msg.get("tabId").and_then(|v| v.as_str()),
                    msg.get("groupId").and_then(|v| v.as_str()),
                ) {
                    if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tid) {
                        t.group_id = Some(gid.to_string());
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "toggleTabGroup" => {
                if let Some(gid) = msg.get("groupId").and_then(|v| v.as_str()) {
                    if let Some(g) = self.session.tab_groups.iter_mut().find(|g| g.id == gid) {
                        g.collapsed = !g.collapsed;
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "toggleMute" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == id) {
                        t.muted = !t.muted;
                        let muted = t.muted;
                        if let Some(wv) = self.tab_wvs.get(id) {
                            set_muted(wv, muted);
                        }
                    }
                    self.push_chrome_state();
                }
            }
            "togglePlayingPlayback" => {
                if let Some(pt) = self.session.tabs.iter().find(|t| t.playing_audio).cloned() {
                    if let Some(wv) = self.tab_wvs.get(&pt.id) {
                        let _ = wv.evaluate_script(
                            "window.__siftTogglePlayback && window.__siftTogglePlayback();",
                        );
                    }
                }
            }
            "sleepTab" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if self.active_tab_id().as_deref() != Some(id) {
                        self.sleep_tab(id);
                    }
                }
            }
            "bookmarkTab" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter().find(|t| t.id == id).cloned() {
                        if !t.is_blank() {
                            self.add_bookmark_entry(
                                t.display_title(),
                                t.url,
                                DEFAULT_BOOKMARK_FOLDER,
                            );
                            self.reveal_bookmarks_bar();
                            self.show_toast("Bookmarked");
                            self.push_chrome_state();
                            self.save_all();
                        }
                    }
                }
            }
            "copyTabUrl" => {
                if let Some(id) = msg.get("tabId").and_then(|v| v.as_str()) {
                    if let Some(t) = self.session.tabs.iter().find(|t| t.id == id) {
                        copy_to_clipboard(HWND(self.main_window.hwnd() as _), &strip_click_ids(&t.url));
                        self.show_toast("Copied clean address");
                    }
                }
            }
            "copyActiveUrl" => {
                if let Some(t) = self.active_tab() {
                    copy_to_clipboard(HWND(self.main_window.hwnd() as _), &strip_click_ids(&t.url));
                    self.show_toast("Copied clean address");
                    self.close_overlay();
                }
            }
            "capturePage" => {
                self.close_overlay();
                self.capture_active_png();
            }
            "translatePage" => {
                self.close_overlay();
                self.translate_active_page();
            }
            "toggleReader" => {
                self.close_overlay();
                self.handle_shortcut("r", true, false);
            }
            "togglePiP" => {
                self.close_overlay();
                self.handle_shortcut("p", true, false);
            }
            "promotePeek" => self.handle_shortcut("o", false, false),
            "splitPeek" => {
                if let Some(u) = self.peek_url.clone() {
                    self.close_peek();
                    self.split_current_with_url(&u);
                }
            }
            "closePeek" => self.close_peek(),
            "clearLooseTabs" => {
                let sid = self.active_space_id();
                let aid = self.active_tab_id();
                let loose_count = self
                    .session
                    .tabs
                    .iter()
                    .filter(|t| t.space_id == sid && !t.pinned)
                    .count();
                let keep_active = self.prefs.clear_keeps_front && loose_count > 1;
                let to_close: Vec<String> = self
                    .session
                    .tabs
                    .iter()
                    .filter(|t| {
                        t.space_id == sid
                            && !t.pinned
                            && (!keep_active || aid.as_deref() != Some(t.id.as_str()))
                    })
                    .map(|t| t.id.clone())
                    .collect();
                for id in to_close {
                    self.close_tab(&id);
                }
            }
            "back" => self.handle_shortcut("[", false, false),
            "forward" => self.handle_shortcut("]", false, false),
            "reload" | "reloadActive" => self.handle_shortcut("r", false, false),
            "stop" => {
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        stop_loading(wv);
                    }
                }
            }
            "toggleSidebar" => self.handle_shortcut("s", false, false),
            "resizeSidebar" => {
                if let Some(raw_w) = msg.get("width").and_then(|v| v.as_f64()) {
                    if self.prefs.narrows_to_icons && raw_w < 140.0 {
                        self.prefs.narrowed = true;
                    } else {
                        self.prefs.narrowed = false;
                        self.prefs.side_width = raw_w.clamp(176.0, 440.0);
                    }
                    self.layout_webviews();
                    if msg.get("commit").and_then(|v| v.as_bool()) == Some(true) {
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "resizeSplit" => {
                if let Some(ratio) = msg.get("ratio").and_then(|v| v.as_f64()) {
                    let r = ratio.clamp(0.2, 0.8);
                    self.pending_split_ratio = Some(r);
                    self.layout_webviews();
                    if msg.get("commit").and_then(|v| v.as_bool()) == Some(true) {
                        self.pending_split_ratio = None;
                        let sid = self.active_space_id();
                        if let Some(aid) = self.active_tab_id() {
                            if let Some(sp) = self
                                .session
                                .splits
                                .iter_mut()
                                .find(|s| s.space_id == sid && (s.left_id == aid || s.right_id == aid))
                            {
                                sp.ratio = r;
                            }
                        }
                        self.save_all();
                    }
                }
            }
            "navigate" => {
                if let Some(u) = msg.get("url").and_then(|v| v.as_str()) {
                    if let Some(aid) = self.active_tab_id() {
                        self.navigate_tab(&aid, u);
                    }
                }
            }
            "querySuggestions" => {
                let target = msg.get("target").and_then(|v| v.as_str()).unwrap_or("home");
                let query = msg.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let sugs = build_suggestions(
                    query,
                    &self.session.tabs,
                    &self.bookmarks,
                    &self.history,
                    &self.prefs,
                );
                self.push_suggestions(target, &sugs);

                let is_private = self.active_tab().map(|t| t.private).unwrap_or(false);
                let q_trim = query.trim();
                if self.prefs.engine_suggests
                    && !is_private
                    && q_trim.len() >= 2
                    && !q_trim.contains("://")
                {
                    if let Some(tpl) = self
                        .prefs
                        .search_engine
                        .suggest_template(&self.prefs.custom_suggest)
                    {
                        self.suggest_seq += 1;
                        let seq = self.suggest_seq;
                        self.pending_suggest_target.insert(seq, target.to_string());
                        self.last_local_suggestions.insert(seq, sugs);
                        fetch_suggestions_async(seq, q_trim.to_string(), tpl, self.proxy.clone());
                    }
                }
            }
            "submitAddress" => {
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let shift = msg.get("shift").and_then(|v| v.as_bool()).unwrap_or(false);
                let in_current = msg.get("inCurrentTab").and_then(|v| v.as_bool()).unwrap_or(true);
                if let Some(dest) = resolve_input(text, &self.prefs, shift) {
                    self.close_morph_omni();
                    if self.overlay_mode.is_some() {
                        self.close_overlay();
                    }
                    if in_current {
                        if let Some(aid) = self.active_tab_id() {
                            self.navigate_tab(&aid, &dest);
                        }
                    } else {
                        self.open_new_tab(&dest, None, false, true);
                    }
                }
            }
            "takeSuggestion" => {
                if let Some(sug) = msg.get("suggestion") {
                    let kind = sug.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    let was_force_new = self.overlay_force_new_tab;
                    self.close_morph_omni();
                    if self.overlay_mode.is_some() {
                        self.close_overlay();
                    }
                    if kind == "command" {
                        if let Some(cmd) = sug.get("command_id").and_then(|v| v.as_str()) {
                            self.run_command_id(cmd);
                        }
                    } else if let Some(tid) = sug.get("tab_id").and_then(|v| v.as_str()) {
                        self.select_tab(tid);
                    } else if let Some(u) = sug.get("url").and_then(|v| v.as_str()) {
                        if was_force_new {
                            self.open_new_tab(u, None, false, true);
                        } else if let Some(aid) = self.active_tab_id() {
                            self.navigate_tab(&aid, u);
                        }
                    }
                    self.layout_webviews();
                    self.push_chrome_state();
                }
            }
            "shortcut" => {
                let k = msg.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let sh = msg.get("shift").and_then(|v| v.as_bool()).unwrap_or(false);
                let al = msg.get("alt").and_then(|v| v.as_bool()).unwrap_or(false);
                self.handle_shortcut(k, sh, al);
            }
            "escapePressed" => self.handle_escape(),
            "setPref" => {
                let key = msg.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let val = msg.get("value").cloned().unwrap_or(Value::Null);
                self.apply_pref_change(key, val);
            }
            "setHomeTune" => {
                let field = msg.get("field").and_then(|v| v.as_str()).unwrap_or("");
                match field {
                    "solid" => {
                        if let Some(v) = msg.get("value").and_then(|v| v.as_str()) {
                            self.prefs.home_tuning.solid = v.into();
                        }
                    }
                    "gradient_a" => {
                        if let Some(v) = msg.get("value").and_then(|v| v.as_str()) {
                            self.prefs.home_tuning.gradient_a = v.into();
                        }
                    }
                    "gradient_b" => {
                        if let Some(v) = msg.get("value").and_then(|v| v.as_str()) {
                            self.prefs.home_tuning.gradient_b = v.into();
                        }
                    }
                    "intensity" => {
                        if let Some(v) = msg.get("value").and_then(|v| v.as_f64()) {
                            self.prefs.home_tuning.intensity = v.clamp(0.2, 1.0);
                        }
                    }
                    "painting_preset" => {
                        if let Some(v) = msg.get("value").and_then(|v| v.as_str()) {
                            self.prefs.home_tuning.painting_preset = v.to_string();
                        }
                    }
                    _ => {}
                }
                self.push_chrome_state();
                self.save_all();
            }
            "setGradientPreset" => {
                if let (Some(a), Some(b), Some(ang)) = (
                    msg.get("a").and_then(|v| v.as_str()),
                    msg.get("b").and_then(|v| v.as_str()),
                    msg.get("angle").and_then(|v| v.as_f64()),
                ) {
                    self.prefs.home_tuning.gradient_a = a.into();
                    self.prefs.home_tuning.gradient_b = b.into();
                    self.prefs.home_tuning.angle = ang;
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "pickThemeImage" => {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg", "webp", "gif"])
                    .pick_file()
                {
                    let theme_dir = store::data_dir().join("Theme");
                    let _ = std::fs::create_dir_all(&theme_dir);
                    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("png");
                    let dest = theme_dir.join(format!("home.{ext}"));
                    if std::fs::copy(&p, &dest).is_ok() {
                        self.prefs.home_tuning.image_path = Some(dest.to_string_lossy().to_string());
                        self.prefs.home_theme = crate::prefs::HomeThemeKind::Image;
                        self.sync_filter_context();
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "pickDownloadsDir" => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.prefs.downloads_dir = dir.to_string_lossy().to_string();
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "relaunchApp" => {
                self.save_all();
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).spawn();
                }
                std::process::exit(0);
            }
            "switchSpace" => {
                if let Some(id) = msg.get("spaceId").and_then(|v| v.as_str()) {
                    self.switch_space(id);
                }
            }
            "createSpace" => {
                let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("Space");
                let colour = msg.get("colour").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
                let id = Uuid::new_v4().to_string();
                let pid = self.active_profile_id();
                self.session.spaces.push(Space {
                    id: id.clone(),
                    name: name.to_string(),
                    colour,
                    icon: "briefcase".into(),
                    profile_name: format!("Space-{}", &id[..8]),
                    profile_id: pid,
                    shares_sign_ins: true,
                });
                self.push_chrome_state();
                self.save_all();
            }
            "renameSpace" => {
                if let (Some(id), Some(name)) = (
                    msg.get("id").and_then(|v| v.as_str()),
                    msg.get("name").and_then(|v| v.as_str()),
                ) {
                    if let Some(sp) = self.session.spaces.iter_mut().find(|s| s.id == id) {
                        sp.name = name.to_string();
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "colourSpace" => {
                if let (Some(id), Some(col)) = (
                    msg.get("id").and_then(|v| v.as_str()),
                    msg.get("colour").and_then(|v| v.as_u64()),
                ) {
                    if let Some(sp) = self.session.spaces.iter_mut().find(|s| s.id == id) {
                        sp.colour = col as usize;
                    }
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "deleteSpace" => {
                if let Some(id) = msg.get("id").and_then(|v| v.as_str()) {
                    if id != "00000000-0000-0000-0000-000000000001" {
                        self.session.spaces.retain(|s| s.id != id);
                        self.session.tabs.retain(|t| t.space_id != id);
                        if self.session.active_space_id == id {
                            self.session.active_space_id =
                                "00000000-0000-0000-0000-000000000001".into();
                        }
                        self.layout_webviews();
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "zoomStep" => {
                if let Some(d) = msg.get("delta").and_then(|v| v.as_f64()) {
                    self.step_zoom(d);
                }
            }
            "zoomReset" => self.set_active_zoom(1.0),
            "toggleShieldHost" => {
                if let Some(h) = msg.get("host").and_then(|v| v.as_str()) {
                    let norm = normalize_host(h);
                    if let Some(pos) = self.prefs.paused_shield_hosts.iter().position(|x| x == &norm)
                    {
                        self.prefs.paused_shield_hosts.remove(pos);
                    } else {
                        self.prefs.paused_shield_hosts.push(norm);
                    }
                    self.sync_filter_context();
                    self.push_overlay_state();
                    self.save_all();
                    if let Some(aid) = self.active_tab_id() {
                        if let Some(wv) = self.tab_wvs.get(&aid) {
                            reload(wv);
                        }
                    }
                }
            }
            "toggleDuskSite" => {
                if let Some(h) = msg.get("host").and_then(|v| v.as_str()) {
                    let norm = normalize_host(h);
                    let cur = self.is_dusk_active(Some(&norm));
                    self.prefs.dusk_sites.insert(norm, !cur);
                    self.push_overlay_state();
                    self.save_all();
                    if let Some(aid) = self.active_tab_id() {
                        if let Some(wv) = self.tab_wvs.get(&aid) {
                            reload(wv);
                        }
                    }
                }
            }
            "toggleAwakeSite" => {
                if let Some(h) = msg.get("host").and_then(|v| v.as_str()) {
                    let norm = normalize_host(h);
                    if let Some(pos) = self.prefs.awake_sites.iter().position(|x| x == &norm) {
                        self.prefs.awake_sites.remove(pos);
                    } else {
                        self.prefs.awake_sites.push(norm);
                    }
                    self.push_overlay_state();
                    self.save_all();
                }
            }
            "startHidePicker" => {
                self.close_overlay();
                self.handle_shortcut("h", true, false);
            }
            "restoreHidden" => {
                if let (Some(host), Some(sel)) = (
                    self.active_tab().and_then(|t| t.host()),
                    msg.get("selector").and_then(|v| v.as_str()),
                ) {
                    if let Some(list) = self.hidden.get_mut(&host) {
                        list.retain(|v| v.selector != sel);
                    }
                    self.reapply_curtain_on_active(&host);
                    self.push_overlay_state();
                    self.save_all();
                }
            }
            "restoreAllHidden" => {
                if let Some(host) = self.active_tab().and_then(|t| t.host()) {
                    self.hidden.remove(&host);
                    self.reapply_curtain_on_active(&host);
                    self.push_overlay_state();
                    self.save_all();
                }
            }
            "saveSiteStyle" => {
                if let (Some(host), Some(css)) = (
                    msg.get("host").and_then(|v| v.as_str()),
                    msg.get("css").and_then(|v| v.as_str()),
                ) {
                    if !host.is_empty() {
                        if css.trim().is_empty() {
                            self.site_styles.remove(host);
                        } else {
                            self.site_styles.insert(host.to_string(), css.to_string());
                        }
                        if let Some(aid) = self.active_tab_id() {
                            if let Some(wv) = self.tab_wvs.get(&aid) {
                                let lit =
                                    serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
                                let _ = wv.evaluate_script(&format!(
                                    "window.__officeSheet && window.__officeSheet('office-site-style', {lit});"
                                ));
                            }
                        }
                        self.save_all();
                        self.close_overlay();
                    }
                }
            }
            "findInPage" => {
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let back = msg.get("backwards").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(aid) = self.active_tab_id() {
                    if let Some(wv) = self.tab_wvs.get(&aid) {
                        let lit = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
                        let _ = wv.evaluate_script(&format!(
                            "window.__siftFind && window.__siftFind({lit}, {back});"
                        ));
                    }
                }
            }
            "closeFind" => self.close_find(),
            "bookmarkCurrent" => {
                self.bookmark_active_tab();
                self.push_overlay_state();
            }
            "addBookmark" => {
                let title = msg.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let folder = msg
                    .get("folder")
                    .and_then(|v| v.as_str())
                    .unwrap_or(DEFAULT_BOOKMARK_FOLDER);
                let Some(url) = msg
                    .get("url")
                    .and_then(|v| v.as_str())
                    .and_then(Self::normalize_bookmark_url)
                else {
                    self.show_toast("Enter a valid website address");
                    return;
                };
                self.add_bookmark_entry(title, url, folder);
                self.reveal_bookmarks_bar();
                self.close_overlay();
                self.show_toast("Bookmark saved");
                self.push_chrome_state();
                self.save_all();
            }
            "createBookmarkFolder" => {
                let name = normalize_bookmark_folder(
                    msg.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                );
                if name == DEFAULT_BOOKMARK_FOLDER
                    && msg.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().is_empty()
                {
                    self.show_toast("Enter a folder name");
                    return;
                }
                self.ensure_bookmark_folder(&name);
                self.reveal_bookmarks_bar();
                self.close_overlay();
                self.show_toast(&format!("Folder “{name}” created"));
                self.push_chrome_state();
                self.save_all();
            }
            "moveBookmark" => {
                if let (Some(id), Some(folder)) = (
                    msg.get("id").and_then(|v| v.as_str()),
                    msg.get("folder").and_then(|v| v.as_str()),
                ) {
                    let folder = self.ensure_bookmark_folder(folder);
                    if let Some(bookmark) = self.bookmarks.iter_mut().find(|b| b.id == id) {
                        bookmark.folder = folder;
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "removeBookmarkFolder" => {
                if let Some(name) = msg.get("name").and_then(|v| v.as_str()) {
                    let name = normalize_bookmark_folder(name);
                    if name != DEFAULT_BOOKMARK_FOLDER {
                        self.bookmark_folders.retain(|f| f != &name);
                        for bookmark in &mut self.bookmarks {
                            if normalize_bookmark_folder(&bookmark.folder) == name {
                                bookmark.folder = DEFAULT_BOOKMARK_FOLDER.into();
                            }
                        }
                        self.push_chrome_state();
                        self.save_all();
                    }
                }
            }
            "removeBookmark" => {
                if let Some(id) = msg.get("id").and_then(|v| v.as_str()) {
                    self.bookmarks.retain(|b| b.id != id);
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "importBookmarks" => {
                let mut added = 0usize;
                for (title, url, folder) in store::discover_chromium_bookmarks() {
                    if !self.bookmarks.iter().any(|b| b.url == url) {
                        self.bookmarks.push(Bookmark {
                            id: Uuid::new_v4().to_string(),
                            title,
                            url,
                            folder,
                            created_at: Utc::now(),
                        });
                        added += 1;
                    }
                }
                if added == 0 {
                    if let Some(file) = rfd::FileDialog::new()
                        .add_filter("Bookmarks HTML", &["html", "htm"])
                        .pick_file()
                    {
                        if let Ok(html) = std::fs::read_to_string(file) {
                            for (title, url) in store::parse_bookmarks_html(&html) {
                                if !self.bookmarks.iter().any(|b| b.url == url) {
                                    self.bookmarks.push(Bookmark {
                                        id: Uuid::new_v4().to_string(),
                                        title,
                                        url,
                                        folder: "Imported".into(),
                                        created_at: Utc::now(),
                                    });
                                    added += 1;
                                }
                            }
                        }
                    }
                }
                reconcile_bookmark_folders(&mut self.bookmark_folders, &self.bookmarks);
                self.reveal_bookmarks_bar();
                self.show_toast(&format!("Imported {added} bookmarks"));
                self.push_chrome_state();
                self.save_all();
            }
            "exportBookmarks" => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_file_name("sift-bookmarks.html")
                    .save_file()
                {
                    let pairs: Vec<(String, String)> = self
                        .bookmarks
                        .iter()
                        .map(|b| (b.title.clone(), b.url.clone()))
                        .collect();
                    if store::export_bookmarks_html(&path, &pairs).is_ok() {
                        self.show_toast("Exported bookmarks");
                    }
                }
            }
            "clearHistory" => {
                self.history.clear();
                self.push_chrome_state();
                self.save_all();
                self.show_toast("History cleared");
            }
            "deleteHistoryUrl" => {
                if let Some(u) = msg.get("url").and_then(|v| v.as_str()) {
                    self.history.retain(|h| h.url != u);
                    self.save_all();
                    self.push_chrome_state();
                    if let Some(target) = msg.get("target").and_then(|v| v.as_str()) {
                        let query = msg.get("query").and_then(|v| v.as_str()).unwrap_or("");
                        let sugs = build_suggestions(
                            query,
                            &self.session.tabs,
                            &self.bookmarks,
                            &self.history,
                            &self.prefs,
                        );
                        self.push_suggestions(target, &sugs);
                    }
                }
            }
            "addHomeTile" => {
                let title = msg.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                let raw_url = msg.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                if !raw_url.is_empty() {
                    let url = if raw_url.contains("://") {
                        raw_url.to_string()
                    } else {
                        format!("https://{raw_url}")
                    };
                    self.session.home_tiles.push(HomeTile {
                        id: Uuid::new_v4().to_string(),
                        title: if title.is_empty() {
                            display_host_or_url(&url)
                        } else {
                            title.to_string()
                        },
                        url,
                    });
                    self.close_overlay();
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "removeHomeTile" => {
                if let Some(id) = msg.get("id").and_then(|v| v.as_str()) {
                    self.session.home_tiles.retain(|t| t.id != id);
                    self.push_chrome_state();
                    self.save_all();
                }
            }
            "openDefaultApps" => {
                store::open_default_apps_settings();
            }
            "pickSyncDir" => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.prefs.sync_dir = Some(dir.to_string_lossy().into_owned());
                    let _ = store::sync_with_folder(
                        &dir,
                        &mut self.prefs,
                        &mut self.session,
                        &mut self.bookmarks,
                    );
                    self.layout_webviews();
                    self.push_chrome_state();
                    self.save_all();
                    self.show_toast("Folder Sync enabled");
                }
            }
            "syncNow" => {
                if let Some(dir) = self.prefs.sync_dir.clone() {
                    match store::sync_with_folder(
                        Path::new(&dir),
                        &mut self.prefs,
                        &mut self.session,
                        &mut self.bookmarks,
                    ) {
                        Ok(_) => {
                            self.push_chrome_state();
                            self.save_all();
                            self.show_toast("Synced folder");
                        }
                        Err(e) => self.show_toast(&e),
                    }
                }
            }
            "importFromBrowser" => {
                let src = msg.get("sourceId").and_then(|v| v.as_str()).unwrap_or("");
                let want_bm = msg.get("bookmarks").and_then(|v| v.as_bool()).unwrap_or(true);
                let want_ext = msg.get("extensions").and_then(|v| v.as_bool()).unwrap_or(true);
                let ext_root = store::data_dir().join("extensions");
                let (bms, ext_dirs) = store::import_browser_source(src, want_bm, want_ext, &ext_root);
                let mut bm_added = 0usize;
                for (title, url, folder) in bms {
                    if !self.bookmarks.iter().any(|b| b.url == url) {
                        self.bookmarks.push(Bookmark {
                            id: Uuid::new_v4().to_string(),
                            title,
                            url,
                            folder,
                            created_at: Utc::now(),
                        });
                        bm_added += 1;
                    }
                }
                reconcile_bookmark_folders(&mut self.bookmark_folders, &self.bookmarks);
                let mut ext_added = 0usize;
                for dir in ext_dirs {
                    if let Ok(info) = inspect_unpacked_extension(&dir) {
                        let id = dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_string();
                        if !id.is_empty() && !self.extensions.iter().any(|e| e.id == id && !e.removed) {
                            self.extensions.retain(|e| e.id != id);
                            self.extensions.push(ExtensionItem {
                                id,
                                native_id: String::new(),
                                name: info.name,
                                version: info.version,
                                description: info.description,
                                dir_path: dir.to_string_lossy().into_owned(),
                                store_url: None,
                                enabled: true,
                                allow_private: false,
                                pinned: true,
                                removed: false,
                                sites: info.sites,
                                popup_page: info.popup_page,
                                options_page: info.options_page,
                            });
                            ext_added += 1;
                        }
                    }
                }
                self.sync_all_extensions();
                self.last_import_summary = Some(format!(
                    "Imported {bm_added} bookmarks & {ext_added} extensions"
                ));
                self.push_chrome_state();
                self.save_all();
                self.show_toast(&format!("Imported {bm_added} bookmarks & {ext_added} extensions"));
            }
            "installExtensionFromStore" => {
                let input = msg.get("input").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                if !input.is_empty() {
                    self.show_toast("Downloading extension from Chrome Web Store...");
                    self.store_install_tab = None;
                    let engine = wry::webview_version().unwrap_or_else(|_| "131.0.6778.204".into());
                    install_extension_from_store_async(
                        input,
                        engine,
                        store::data_dir().join("extensions"),
                        self.proxy.clone(),
                    );
                }
            }
            "openChromeWebStore" => {
                self.open_new_tab(
                    "https://chromewebstore.google.com/category/extensions",
                    None,
                    false,
                    true,
                );
            }
            "loadUnpackedExtension" => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    match inspect_unpacked_extension(&dir) {
                        Ok(info) => {
                            let id = Uuid::new_v4().to_string();
                            let dir_path = dir.to_string_lossy().into_owned();
                            self.extensions.retain(|e| e.dir_path != dir_path);
                            self.extensions.push(ExtensionItem {
                                id,
                                native_id: String::new(),
                                name: info.name.clone(),
                                version: info.version,
                                description: info.description,
                                dir_path,
                                store_url: None,
                                enabled: true,
                                allow_private: false,
                                pinned: true,
                                removed: false,
                                sites: info.sites,
                                popup_page: info.popup_page,
                                options_page: info.options_page,
                            });
                            self.sync_all_extensions();
                            self.push_overlay_state();
                            self.save_all();
                            self.show_toast(&format!("Loaded extension {}", info.name));
                        }
                        Err(e) => self.show_toast(&e),
                    }
                }
            }
            "toggleExtension" => {
                let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let en = msg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                if let Some(e) = self.extensions.iter_mut().find(|e| e.id == id) {
                    e.enabled = en;
                }
                self.sync_all_extensions();
                self.push_overlay_state();
                self.save_all();
            }
            "toggleExtensionPrivate" => {
                let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let allow = msg.get("allow").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(e) = self.extensions.iter_mut().find(|e| e.id == id) {
                    e.allow_private = allow;
                }
                self.sync_all_extensions();
                self.save_all();
            }
            "removeExtension" => {
                let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(e) = self.extensions.iter_mut().find(|e| e.id == id) {
                    e.removed = true;
                    self.sync_all_extensions();
                    self.push_overlay_state();
                    self.save_all();
                    self.show_toast("Removed extension");
                }
            }
            "openExtensionPage" => {
                let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let kind = ExtensionPage::from_request(
                    msg.get("page").and_then(|v| v.as_str()).unwrap_or("popup"),
                );
                let url = self
                    .extensions
                    .iter()
                    .find(|e| e.id == id && e.enabled && !e.removed && !e.native_id.is_empty())
                    .and_then(|e| {
                        let page = match kind {
                            ExtensionPage::Options => &e.options_page,
                            ExtensionPage::ActionPopup => &e.popup_page,
                        };
                        page.as_ref().map(|p| format!("chrome-extension://{}/{p}", e.native_id))
                    });
                match (kind, url) {
                    (ExtensionPage::Options, Some(url)) => {
                        self.open_new_tab(&url, None, false, true);
                    }
                    (ExtensionPage::ActionPopup, Some(url)) => {
                        self.open_extension_action_popup(&url);
                    }
                    (_, None) => self.show_toast("Open a web page first so the extension can load"),
                }
            }
            "createProfile" => {
                let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("Work").trim();
                let clean_name = if name.is_empty() { "Work" } else { name };
                let slug = format!(
                    "p_{}",
                    clean_name
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .collect::<String>()
                        .to_lowercase()
                );
                let pid = if slug.len() > 2 && !self.session.profiles.iter().any(|p| p.id == slug) {
                    slug
                } else {
                    Uuid::new_v4().simple().to_string()[..10].to_string()
                };
                self.session.profiles.push(Profile {
                    id: pid.clone(),
                    name: clean_name.to_string(),
                    icon: "person".into(),
                    colour: (self.session.profiles.len() % 5) + 1,
                });
                self.push_overlay_state();
                self.save_all();
                self.show_toast(&format!("Created profile {clean_name}"));
            }
            "switchProfile" => {
                if let Some(pid) = msg.get("profileId").and_then(|v| v.as_str()) {
                    self.switch_profile(pid);
                }
            }
            "deleteProfile" => {
                if let Some(id) = msg.get("id").and_then(|v| v.as_str()) {
                    if id != "personal" {
                        self.session.profiles.retain(|p| p.id != id);
                        for sp in &mut self.session.spaces {
                            if sp.profile_id == id {
                                sp.profile_id = "personal".into();
                            }
                        }
                        if self.session.active_profile_id == id {
                            self.switch_profile("personal");
                        } else {
                            self.push_overlay_state();
                            self.save_all();
                        }
                    }
                }
            }
            "setSpaceProfile" => {
                if let (Some(id), Some(pid)) = (
                    msg.get("id").and_then(|v| v.as_str()),
                    msg.get("profileId").and_then(|v| v.as_str()),
                ) {
                    if let Some(sp) = self.session.spaces.iter_mut().find(|s| s.id == id) {
                        sp.profile_id = pid.to_string();
                    }
                    self.push_overlay_state();
                    self.save_all();
                }
            }
            "restoreArchivedTab" => {
                if let Some(id) = msg.get("id").and_then(|v| v.as_str()) {
                    if let Some(pos) = self.session.archived_tabs.iter().position(|t| t.id == id) {
                        let arch = self.session.archived_tabs.remove(pos);
                        self.open_new_tab(&arch.url, Some(&arch.space_id), false, true);
                        self.push_overlay_state();
                        self.save_all();
                    }
                }
            }
            "clearArchive" => {
                self.session.archived_tabs.clear();
                self.push_overlay_state();
                self.save_all();
            }
            "openDownloadsFolder" => {
                let _ = std::process::Command::new("explorer")
                    .arg(&self.prefs.downloads_dir)
                    .spawn();
            }
            "openDataDir" => {
                let _ = std::process::Command::new("explorer")
                    .arg(store::data_dir())
                    .spawn();
            }
            "openPath" => {
                if let Some(p) = msg.get("path").and_then(|v| v.as_str()) {
                    let _ = std::process::Command::new("explorer")
                        .arg(format!("/select,{p}"))
                        .spawn();
                }
            }
            _ => {}
        }
    }

    fn run_command_id(&mut self, cmd: &str) {
        match cmd {
            "open_settings" | "settings_general" => self.open_settings_section("general"),
            "settings_appearance" => self.open_settings_section("appearance"),
            "settings_themes" => self.open_settings_section("themes"),
            "settings_tabs" => self.open_settings_section("tabs"),
            "settings_browsing" => self.open_settings_section("browsing"),
            "settings_spaces" => self.open_settings_section("spaces"),
            "settings_privacy" => self.open_settings_section("privacy"),
            "settings_extensions" => self.open_settings_section("extensions"),
            "settings_shortcuts" => self.open_settings_section("keyboard"),
            "sign_in_gmail" => {
                self.open_new_tab("https://accounts.google.com/signin", None, false, true);
            }
            "create_google_account" => {
                self.open_new_tab("https://accounts.google.com/SignUp", None, false, true);
            }
            "toggle_reader" => self.handle_shortcut("r", true, false),
            "toggle_hide" => self.handle_shortcut("h", true, false),
            "toggle_dusk" => self.handle_shortcut("d", true, false),
            "toggle_sidebar" => self.handle_shortcut("s", false, false),
            "open_bookmarks" => self.open_internal_tab("sift://bookmarks"),
            "open_history" => self.open_internal_tab("sift://history"),
            "open_downloads" => self.open_internal_tab("sift://downloads"),
            "open_archive" => self.open_internal_tab("sift://archive"),
            "split_current" => self.split_current_with_url(""),
            "new_private" => {
                self.open_new_tab("", None, true, true);
            }
            "capture_page" => self.capture_active_png(),
            "toggle_pip" => self.handle_shortcut("p", true, false),
            "site_style" => self.open_overlay("siteStyle", "", false),
            "open_hidden_list" => self.open_overlay("hiddenList", "", false),
            "translate_page" => self.translate_active_page(),
            "arc_setup" => {
                self.prefs.set_up_like_arc();
                self.layout_webviews();
                self.push_chrome_state();
                self.save_all();
                self.show_toast("Applied Arc-style layout");
            }
            "shortcuts_sheet" => self.open_settings_section("keyboard"),
            _ => {}
        }
    }

    fn open_settings_section(&mut self, section: &str) {
        let lit = serde_json::to_string(section).unwrap_or_else(|_| "\"general\"".into());
        let _ = self.chrome_wv.evaluate_script(&format!(
            "window.__openSettingsPage && window.__openSettingsPage({lit});"
        ));
        self.open_internal_tab("sift://settings");
    }

    fn switch_profile(&mut self, profile_id: &str) {
        let old_pid = self.active_profile_id();
        store::save_json(&store::scoped_store_name("bookmarks", &old_pid), &self.bookmarks);
        store::save_json(
            &store::scoped_store_name("bookmark-folders", &old_pid),
            &self.bookmark_folders,
        );
        store::save_json(&store::scoped_store_name("history", &old_pid), &self.history);

        self.session.active_profile_id = profile_id.to_string();
        if let Some(sp_id) = self
            .session
            .spaces
            .iter()
            .find(|s| s.profile_id == profile_id)
            .map(|s| s.id.clone())
        {
            self.session.active_space_id = sp_id;
        } else {
            let prof = self.profile_by_id(profile_id);
            let mut sp = Space::personal();
            sp.id = Uuid::new_v4().to_string();
            sp.name = prof.name.clone();
            sp.profile_name = prof.name;
            sp.profile_id = profile_id.to_string();
            sp.colour = prof.colour;
            let sp_id = sp.id.clone();
            self.session.spaces.push(sp);
            let blank = Tab::new(&sp_id, "", false);
            let bid = blank.id.clone();
            self.session.tabs.push(blank);
            self.session.active_tab_by_space.insert(sp_id.clone(), bid);
            self.session.active_space_id = sp_id;
        }

        self.bookmarks = store::load_json(&store::scoped_store_name("bookmarks", profile_id));
        self.bookmark_folders =
            store::load_json(&store::scoped_store_name("bookmark-folders", profile_id));
        reconcile_bookmark_folders(&mut self.bookmark_folders, &self.bookmarks);
        self.history = store::load_json(&store::scoped_store_name("history", profile_id));
        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
        self.show_toast("Switched profile");
    }

    fn reapply_curtain_on_active(&self, host: &str) {
        let css = self.curtain_css_for(Some(host));
        let lit = serde_json::to_string(&css).unwrap_or_else(|_| "\"\"".into());
        if let Some(aid) = self.active_tab_id() {
            if let Some(wv) = self.tab_wvs.get(&aid) {
                let _ = wv.evaluate_script(&format!(
                    "window.__officeVeil && window.__officeVeil.apply({lit});"
                ));
            }
        }
    }

    fn apply_pref_change(&mut self, key: &str, val: Value) {
        let b = val.as_bool();
        let s = val.as_str();
        match key {
            "gpu_mode" => {
                if let Some(m) = s.and_then(|x| serde_json::from_value::<GpuMode>(json!(x)).ok()) {
                    self.prefs.gpu_mode = m;
                    self.gpu_restart_needed = true;
                }
            }
            "low_memory_mode" => {
                if let Some(v) = b {
                    self.prefs.low_memory_mode = v;
                }
            }
            "starts_fresh" => {
                if let Some(v) = b {
                    self.prefs.starts_fresh = v;
                }
            }
            "confirm_quit" => {
                if let Some(v) = b {
                    self.prefs.confirm_quit = v;
                }
            }
            "asks_where_to_save" => {
                if let Some(v) = b {
                    self.prefs.asks_where_to_save = v;
                }
            }
            "downloads_button_always" => {
                if let Some(v) = b {
                    self.prefs.downloads_button_always = v;
                }
            }
            "look" => {
                if let Some(l) = s.and_then(|x| serde_json::from_value::<Look>(json!(x)).ok()) {
                    self.prefs.look = l;
                    let dark = self.effective_dark();
                    set_window_class_bg(&self.main_window, dark);
                    apply_dwm_window_style(&self.main_window, dark, self.prefs.glass);
                    set_chrome_transparent(&self.chrome_wv, self.prefs.glass, dark);
                    let wt = self.wry_theme();
                    let scheme_look = if dark { Look::Dark } else { Look::Light };
                    let tab_bg = if dark { (15, 15, 18, 255) } else { (255, 255, 255, 255) };
                    let _ = self.chrome_wv.set_theme(wt);
                    set_preferred_color_scheme(&self.chrome_wv, scheme_look);
                    for wv in self.tab_wvs.values() {
                        let _ = wv.set_theme(wt);
                        let _ = wv.set_background_color(tab_bg);
                        set_preferred_color_scheme(wv, scheme_look);
                    }
                    if let Some(pwv) = &self.peek_wv {
                        let _ = pwv.set_theme(wt);
                        set_preferred_color_scheme(pwv, scheme_look);
                    }
                    if let Some(popup) = &self.popup_wv {
                        let _ = popup.set_theme(wt);
                        let _ = popup.set_background_color(tab_bg);
                        set_preferred_color_scheme(popup, scheme_look);
                    }
                    for popup in &self.popup_stack {
                        let _ = popup.webview.set_theme(wt);
                        set_preferred_color_scheme(&popup.webview, scheme_look);
                    }
                }
            }
            "glass" => {
                if let Some(v) = b {
                    self.prefs.glass = v;
                    let dark = self.effective_dark();
                    apply_dwm_window_style(&self.main_window, dark, self.prefs.glass);
                    set_chrome_transparent(&self.chrome_wv, self.prefs.glass, dark);
                }
            }
            "glass_clear" => {
                if let Some(v) = val.as_f64() {
                    self.prefs.glass_clear = v.clamp(0.0, 1.0);
                }
            }
            "glass_grain" => {
                if let Some(v) = val.as_f64() {
                    self.prefs.glass_grain = v.clamp(0.0, 1.0);
                }
            }
            "liquid_tabs" => {
                if let Some(v) = b {
                    self.prefs.liquid_tabs = v;
                }
            }
            "handoff" => {
                if let Some(v) = b {
                    self.prefs.handoff = v;
                }
            }
            "sync_dir" => {
                if val.is_null() {
                    self.prefs.sync_dir = None;
                } else if let Some(v) = s {
                    self.prefs.sync_dir = Some(v.to_string());
                }
            }
            "profiles_in_one_window" => {
                if let Some(v) = b {
                    self.prefs.profiles_in_one_window = v;
                }
            }
            "accent_color" => {
                if let Some(v) = s {
                    self.prefs.accent_color = v.to_string();
                }
            }
            "card_radius" => {
                if let Some(v) = val.as_f64() {
                    self.prefs.card_radius = v.clamp(0.0, 20.0);
                }
            }
            "darkens_pages" => {
                if let Some(v) = b {
                    self.prefs.darkens_pages = v;
                }
            }
            "tabs_layout" => {
                if let Some(l) = s.and_then(|x| serde_json::from_value::<TabsLayout>(json!(x)).ok())
                {
                    self.prefs.tabs_layout = l;
                }
            }
            "window_controls" => {
                if let Some(wc) =
                    s.and_then(|x| serde_json::from_value::<WindowControlsStyle>(json!(x)).ok())
                {
                    self.prefs.window_controls = wc;
                }
            }
            "side_hides" => {
                if let Some(v) = b {
                    self.prefs.side_hides = v;
                }
            }
            "cards" => {
                if let Some(v) = b {
                    self.prefs.cards = v;
                }
            }
            "address_shown" => {
                if let Some(v) = b {
                    self.prefs.address_shown = v;
                }
            }
            "address_place" => {
                if let Some(p) =
                    s.and_then(|x| serde_json::from_value::<AddressPlace>(json!(x)).ok())
                {
                    self.prefs.address_place = p;
                }
            }
            "loading_line" => {
                if let Some(v) = b {
                    self.prefs.loading_line = v;
                }
            }
            "roomy_tabs" => {
                if let Some(v) = b {
                    self.prefs.roomy_tabs = v;
                }
            }
            "glyph" => {
                if let Some(g) =
                    s.and_then(|x| serde_json::from_value::<crate::prefs::GlyphMode>(json!(x)).ok())
                {
                    self.prefs.glyph = g;
                }
            }
            "high_contrast_text" => {
                if let Some(v) = b {
                    self.prefs.high_contrast_text = v;
                }
            }
            "bookmarks_bar" => {
                if let Some(v) = b {
                    self.prefs.bookmarks_bar = v;
                }
            }
            "bookmarks_side" => {
                if let Some(v) = b {
                    self.prefs.bookmarks_side = v;
                }
            }
            "reduce_animations" => {
                if let Some(v) = b {
                    self.prefs.reduce_animations = v;
                }
            }
            "fold_to_icons" => {
                if let Some(v) = b {
                    self.prefs.fold_to_icons = v;
                }
            }
            "narrows_to_icons" => {
                if let Some(v) = b {
                    self.prefs.narrows_to_icons = v;
                }
            }
            "compact_strip" => {
                if let Some(v) = b {
                    self.prefs.compact_strip = v;
                }
            }
            "scrollbars_fade" => {
                if let Some(v) = b {
                    self.prefs.scrollbars_fade = v;
                    self.gpu_restart_needed = true;
                }
            }
            "hides_back" => {
                if let Some(v) = b {
                    self.prefs.hides_back = v;
                }
            }
            "hides_forward" => {
                if let Some(v) = b {
                    self.prefs.hides_forward = v;
                }
            }
            "hides_reload" => {
                if let Some(v) = b {
                    self.prefs.hides_reload = v;
                }
            }
            "hides_bookmarks_door" => {
                if let Some(v) = b {
                    self.prefs.hides_bookmarks_door = v;
                }
            }
            "home_theme" => {
                if let Some(ht) = s.and_then(|x| {
                    serde_json::from_value::<crate::prefs::HomeThemeKind>(json!(x)).ok()
                }) {
                    self.prefs.home_theme = ht;
                }
            }
            "new_tab_place" => {
                if let Some(np) =
                    s.and_then(|x| serde_json::from_value::<NewTabPlace>(json!(x)).ok())
                {
                    self.prefs.new_tab_place = np;
                }
            }
            "lazy_tabs" => {
                if let Some(v) = b {
                    self.prefs.lazy_tabs = v;
                }
            }
            "sleep_choice" => {
                if let Some(sc) = s.and_then(|x| {
                    serde_json::from_value::<crate::prefs::SleepChoice>(json!(x)).ok()
                }) {
                    self.prefs.sleep_choice = sc;
                }
            }
            "dims_sleeping_tabs" => {
                if let Some(v) = b {
                    self.prefs.dims_sleeping_tabs = v;
                }
            }
            "shows_tab_memory" => {
                if let Some(v) = b {
                    self.prefs.shows_tab_memory = v;
                }
            }
            "tab_life" => {
                if let Some(tl) =
                    s.and_then(|x| serde_json::from_value::<crate::prefs::TabLife>(json!(x)).ok())
                {
                    self.prefs.tab_life = tl;
                }
            }
            "close_goes_back" => {
                if let Some(v) = b {
                    self.prefs.close_goes_back = v;
                }
            }
            "keep_window_after_last" => {
                if let Some(v) = b {
                    self.prefs.keep_window_after_last = v;
                }
            }
            "floating_new_tab" => {
                if let Some(v) = b {
                    self.prefs.floating_new_tab = v;
                }
            }
            "home_tiles" => {
                if let Some(v) = b {
                    self.prefs.home_tiles = v;
                }
            }
            "shows_tab_shortcuts" => {
                if let Some(v) = b {
                    self.prefs.shows_tab_shortcuts = v;
                }
            }
            "shows_address_on_tab" => {
                if let Some(v) = b {
                    self.prefs.shows_address_on_tab = v;
                }
            }
            "tab_click_renames" => {
                if let Some(v) = b {
                    self.prefs.tab_click_renames = v;
                }
            }
            "search_engine" => {
                if let Some(se) = s.and_then(|x| {
                    serde_json::from_value::<crate::prefs::SearchEngine>(json!(x)).ok()
                }) {
                    self.prefs.search_engine = se;
                }
            }
            "custom_engine" => {
                if let Some(v) = s {
                    self.prefs.custom_engine = v.into();
                }
            }
            "engine_suggests" => {
                if let Some(v) = b {
                    self.prefs.engine_suggests = v;
                }
            }
            "return_takes_top" => {
                if let Some(v) = b {
                    self.prefs.return_takes_top = v;
                }
            }
            "page_zoom" => {
                if let Some(z) = val.as_f64() {
                    self.prefs.page_zoom = z;
                }
            }
            "waits_for_play" => {
                if let Some(v) = b {
                    self.prefs.waits_for_play = v;
                    self.gpu_restart_needed = true;
                }
            }
            "sites_styles" => {
                if let Some(v) = b {
                    self.prefs.sites_styles = v;
                }
            }
            "uses_spaces" => {
                if let Some(v) = b {
                    self.prefs.uses_spaces = v;
                }
            }
            "space_buttons" => {
                if let Some(v) = b {
                    self.prefs.space_buttons = v;
                }
            }
            "lists_pins" => {
                if let Some(v) = b {
                    self.prefs.lists_pins = v;
                }
            }
            "pin_colours" => {
                if let Some(v) = b {
                    self.prefs.pin_colours = v;
                }
            }
            "pin_links_new_tab" => {
                if let Some(v) = b {
                    self.prefs.pin_links_new_tab = v;
                }
            }
            "swipe_back_closes_tab" => {
                if let Some(v) = b {
                    self.prefs.swipe_back_closes_tab = v;
                }
            }
            "floating_video_on_leave" => {
                if let Some(v) = b {
                    self.prefs.floating_video_on_leave = v;
                }
            }
            "links_small_window" => {
                if let Some(v) = b {
                    self.prefs.links_small_window = v;
                }
            }
            "translate_lang" => {
                if let Some(v) = s {
                    self.prefs.translate_lang = v.to_string();
                }
            }
            "shielded" => {
                if let Some(v) = b {
                    self.prefs.shielded = v;
                    self.sync_filter_context();
                }
            }
            "removes_click_ids" => {
                if let Some(v) = b {
                    self.prefs.removes_click_ids = v;
                }
            }
            "sends_privacy_signal" => {
                if let Some(v) = b {
                    self.prefs.sends_privacy_signal = v;
                    self.sync_filter_context();
                }
            }
            "tries_https_first" => {
                if let Some(v) = b {
                    self.prefs.tries_https_first = v;
                }
            }
            "custom_filters" => {
                if let Some(v) = s {
                    self.prefs.custom_filters = v.into();
                    self.sync_filter_context();
                }
            }
            "peeks_links" => {
                if let Some(v) = b {
                    self.prefs.peeks_links = v;
                }
            }
            "option_split" => {
                if let Some(v) = b {
                    self.prefs.option_split = v;
                }
            }
            "split_controls" => {
                if let Some(v) = b {
                    self.prefs.split_controls = v;
                }
            }
            "backspace_back" => {
                if let Some(v) = b {
                    self.prefs.backspace_back = v;
                }
            }
            "escape_stops" => {
                if let Some(v) = b {
                    self.prefs.escape_stops = v;
                }
            }
            _ => {}
        }
        self.layout_webviews();
        self.push_chrome_state();
        self.save_all();
    }

    fn handle_page_message(&mut self, tab_id: &str, raw: &str) {
        let Ok(mut msg) = serde_json::from_str::<Value>(raw) else { return };
        let kind = msg.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let tab_id = tab_id.to_string();
        if let Some(obj) = msg.as_object_mut() {
            obj.insert("tabId".into(), json!(tab_id));
        }
        match kind.as_str() {
            "escapePressed" => self.handle_escape(),
            "hoverLink" => {
                let url = msg.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let lit = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
                let _ = self.chrome_wv.evaluate_script(&format!(
                    "window.__setHoverLink && window.__setHoverLink({lit});"
                ));
            }
            "openSplitLink" => {
                if self.prefs.option_split {
                    if let Some(u) = msg.get("url").and_then(|v| v.as_str()) {
                        self.split_current_with_url(u);
                    }
                }
            }
            "installFromStore" => self.confirm_store_install(&tab_id),
            "peekLink" => {
                if let Some(u) = msg.get("url").and_then(|v| v.as_str()) {
                    self.open_peek(u);
                }
            }
            "pageContextMenu" => {
                let (cx, cy, cw, _) = self.card_logical_rect();
                let mut offset_x = cx;
                let sid = self.active_space_id();
                if let Some(sp) = self
                    .session
                    .splits
                    .iter()
                    .find(|s| s.space_id == sid && s.right_id == tab_id)
                {
                    let ratio = self.pending_split_ratio.unwrap_or(sp.ratio).clamp(0.2, 0.8);
                    let left_w = (cw * ratio - 5.0).max(20.0);
                    offset_x = cx + left_w + 10.0;
                }
                let local_x = msg.get("x").and_then(|v| v.as_f64()).unwrap_or(100.0);
                let local_y = msg.get("y").and_then(|v| v.as_f64()).unwrap_or(100.0);
                let tab = self.session.tabs.iter().find(|t| t.id == tab_id);
                let can_back = tab.map(|t| t.can_go_back).unwrap_or(false);
                let can_fwd = tab.map(|t| t.can_go_forward).unwrap_or(false);
                let reader = tab.map(|t| t.reader_mode).unwrap_or(false);

                if let Some(obj) = msg.as_object_mut() {
                    obj.insert("x".into(), json!((offset_x + local_x).round()));
                    obj.insert("y".into(), json!((cy + local_y).round()));
                    obj.insert("canBack".into(), json!(can_back));
                    obj.insert("canForward".into(), json!(can_fwd));
                    obj.insert("readerMode".into(), json!(reader));
                    obj.insert("tabId".into(), json!(&tab_id));
                }
                self.pending_page_ctx = Some(msg);

                if self.tab_wvs.contains_key(&tab_id) {
                    let seq = self.next_preview_seq(PendingPreview::PageContextMenu);
                    if let Some(wv) = self.tab_wvs.get(&tab_id) {
                        capture_preview_async(
                            wv,
                            self.proxy.clone(),
                            PreviewPurpose::OverlayBackdrop(seq),
                        );
                    }
                }
            }
            "findResult" => {
                let count = msg.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                self.find_count = count;
                self.push_chrome_state();
            }
            "dirtyInput" => {
                if let Some(t) = self.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                    t.has_dirty_input = true;
                }
            }
            "veilHide" => {
                if let (Some(sel), Some(label)) = (
                    msg.get("selector").and_then(|v| v.as_str()),
                    msg.get("label").and_then(|v| v.as_str()),
                ) {
                    let host = self
                        .session
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .and_then(|t| t.host());
                    if let Some(h) = host {
                        let print = msg
                            .get("print")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let veil = Veil {
                            selector: sel.to_string(),
                            label: label.to_string(),
                            note: None,
                            print,
                            family: None,
                            shape: None,
                            date: Utc::now(),
                        };
                        let list = self.hidden.entry(h.clone()).or_default();
                        if !list.iter().any(|v| v.selector == veil.selector) {
                            list.push(veil);
                        }
                        self.reapply_curtain_on_active(&h);
                        self.save_all();
                        self.show_toast(&format!("Hid {label}"));
                    }
                }
            }
            _ => {}
        }
    }

    fn on_wake_tick(&mut self) {
        let now = Utc::now().timestamp();
        let active_id = self.active_tab_id();
        let space_id = self.active_space_id();

        let mut changed_mem = false;
        if !self.fullscreen && self.prefs.shows_tab_memory {
            for tab in &mut self.session.tabs {
                if let Some(wv) = self.tab_wvs.get(&tab.id) {
                    if let Some(mb) = query_renderer_memory_mb(wv) {
                        let prev = tab.memory_mb.unwrap_or(-99.0);
                        if (mb - prev).abs() >= 4.0 {
                            tab.memory_mb = Some(mb);
                            changed_mem = true;
                        }
                    }
                } else if tab.memory_mb.is_some() {
                    tab.memory_mb = None;
                    changed_mem = true;
                }
            }
        }

        if let Some(wait) = self.prefs.sleep_choice.wait_secs() {
            let split_partner = active_id.as_ref().and_then(|aid| {
                self.session.splits.iter().find_map(|s| {
                    if &s.left_id == aid {
                        Some(s.right_id.clone())
                    } else if &s.right_id == aid {
                        Some(s.left_id.clone())
                    } else {
                        None
                    }
                })
            });

            let to_sleep: Vec<String> = self
                .session
                .tabs
                .iter()
                .filter(|t| {
                    t.is_live
                        && active_id.as_deref() != Some(t.id.as_str())
                        && split_partner.as_deref() != Some(t.id.as_str())
                        && !(t.pinned && t.space_id == space_id)
                        && !t.playing_audio
                        && !t.has_dirty_input
                        && !t.awake_pinned
                        && !t
                            .host()
                            .map(|h| self.prefs.awake_sites.contains(&h))
                            .unwrap_or(false)
                        && (now - t.last_touched) >= wait as i64
                })
                .map(|t| t.id.clone())
                .collect();
            for tid in to_sleep {
                self.sleep_tab(&tid);
            }
        }

        if let Some(life) = self.prefs.tab_life.secs() {
            let pid = self.active_profile_id();
            let to_close: Vec<String> = self
                .session
                .tabs
                .iter()
                .filter(|t| {
                    !t.pinned
                        && !t.private
                        && !t.playing_audio
                        && active_id.as_deref() != Some(t.id.as_str())
                        && (now - t.last_touched) >= life as i64
                })
                .map(|t| t.id.clone())
                .collect();
            for tid in to_close {
                if let Some(tab) = self.session.tabs.iter().find(|t| t.id == tid).cloned() {
                    if !tab.is_blank() {
                        self.session.archived_tabs.insert(
                            0,
                            ArchivedTab {
                                id: Uuid::new_v4().to_string(),
                                title: tab.display_title(),
                                url: tab.url.clone(),
                                space_id: tab.space_id.clone(),
                                profile_id: pid.clone(),
                                archived_at: now,
                            },
                        );
                    }
                }
                self.close_tab(&tid);
            }
            prune_archived_tabs(&mut self.session.archived_tabs, now);
        }

        // Refresh Live RSS folders every 15 minutes
        for f in &mut self.session.pin_folders {
            if let Some(feed_url) = &f.feed_url {
                if now - f.last_checked >= 900 {
                    f.last_checked = now;
                    fetch_rss_feed_async(f.id.clone(), feed_url.clone(), self.proxy.clone());
                }
            }
        }

        if changed_mem && self.prefs.shows_tab_memory {
            self.push_chrome_state();
        }
        self.trim_ram_if_idle(false);
    }
}

/// Accepts a message only if it carries the key given to that tab's script.
fn unwrap_page_message(body: &str, key: &str) -> Option<String> {
    let mut envelope: Value = serde_json::from_str(body).ok()?;
    if envelope.get("key")?.as_str()? != key {
        return None;
    }
    Some(envelope.get_mut("msg")?.take().to_string())
}

/// What a tab's popup handler needs; it runs outside `App`.
#[derive(Clone)]
struct PopupHost {
    window: isize,
    private: bool,
    profile_name: String,
    space_id: String,
    filter_ctx: Arc<RwLock<FilterContext>>,
    proxy: tao::event_loop::EventLoopProxy<EngineEvent>,
}

impl HasWindowHandle for PopupHost {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.window).ok_or(HandleError::Unavailable)?;
        // SAFETY: the main window outlives every tab webview and its handlers.
        Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(hwnd).into()) })
    }
}

thread_local! {
    /// A popup built by a handler, waiting for `App` to take ownership.
    static PENDING_POPUP: RefCell<Option<WebView>> = const { RefCell::new(None) };
}

fn handle_new_window(
    host: &PopupHost,
    proxy_nw: &tao::event_loop::EventLoopProxy<EngineEvent>,
    space_id: &str,
    url: String,
    features: wry::NewWindowFeatures,
) -> NewWindowResponse {
    if is_sign_in_popup(&url) {
        // Sift builds the popup so it gets the same protection as
        // a tab. If that fails it stays closed.
        let size = features.size.map(|s| (s.width, s.height));
        let pos = features.position.map(|p| (p.x, p.y));
        let (width, height) = clamp_popup_size(
            size.map(|s| s.0),
            size.map(|s| s.1),
            DEFAULT_SIGN_IN_WIDTH,
            DEFAULT_SIGN_IN_HEIGHT,
        );
        return match build_popup(
            host,
            features.opener.environment,
            &url,
            Some(width),
            Some(height),
            pos.map(|p| p.0),
            pos.map(|p| p.1),
            false,
        ) {
            Some(webview) => {
                let _ = host.proxy.send_event(EngineEvent::PopupOpened {
                    url,
                    width,
                    height,
                    x: pos.map(|p| p.0),
                    y: pos.map(|p| p.1),
                });
                NewWindowResponse::Create { webview }
            }
            None => NewWindowResponse::Deny,
        };
    }
    let _ = proxy_nw.send_event(EngineEvent::OpenLinkInTab {
        url,
        space_id: space_id.to_string(),
        background: false,
    });
    NewWindowResponse::Deny
}

/// Creates the webview for a sign-in or extension popup. It keeps the opener's
/// environment and profile, which `window.opener` needs, applies the Shield,
/// and does not share Peek's webview ID.
fn build_popup(
    host: &PopupHost,
    env: ICoreWebView2Environment,
    url: &str,
    width: Option<f64>,
    height: Option<f64>,
    x: Option<f64>,
    y: Option<f64>,
    load_url: bool,
) -> Option<ICoreWebView2> {
    let (pw, ph) = clamp_popup_size(
        width,
        height,
        DEFAULT_SIGN_IN_WIDTH,
        DEFAULT_SIGN_IN_HEIGHT,
    );
    let shield_css = {
        let page_host = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()));
        host.filter_ctx
            .read()
            .ok()
            .map(|ctx| ctx.shield.cosmetic_css_for(page_host.as_deref()))
            .unwrap_or_default()
    };
    let init_js = format!(
        "{}\n{}",
        popup_init_script(&shield_css),
        scripts::SMOOTH_SCROLL_JS
    );
    let filter_nav = host.filter_ctx.clone();
    let proxy_nav = host.proxy.clone();
    let nested_host = host.clone();
    let nested_proxy = host.proxy.clone();
    let nested_space = host.space_id.clone();
    let mut builder = WebViewBuilder::new()
        .with_environment(env.clone())
        .with_incognito(host.private)
        .with_profile_name(&host.profile_name)
        .with_bounds(App::make_rect(x.unwrap_or(0.0), y.unwrap_or(0.0), pw, ph))
        .with_browser_extensions_enabled(true)
        .with_devtools(true)
        .with_default_context_menus(false)
        .with_browser_accelerator_keys(false)
        .with_initialization_script(&init_js)
        .with_ipc_handler({
            let proxy_ipc = host.proxy.clone();
            move |req| {
                let _ = proxy_ipc.send_event(EngineEvent::PopupIpc {
                    raw: req.body().to_string(),
                });
            }
        })
        .with_navigation_handler(move |nav_url| {
            if let Ok(mut ctx) = filter_nav.write() {
                ctx.tab_urls.insert(POPUP_ID.into(), nav_url.clone());
            }
            let _ = proxy_nav.send_event(EngineEvent::PopupNavigated { url: nav_url });
            true
        })
        .with_new_window_req_handler(move |nested_url, features| {
            handle_new_window(&nested_host, &nested_proxy, &nested_space, nested_url, features)
        });
    // Sign-in popups are navigated by WebView2 after SetNewWindow. Extension
    // action popups are opened by Sift, so they need the URL here.
    if load_url {
        builder = builder.with_url(url);
    }
    let popup = builder.build_as_child(host).ok()?;
    attach_tab_com_hooks(
        POPUP_ID.into(),
        &popup,
        &env,
        host.filter_ctx.clone(),
        host.proxy.clone(),
    );
    attach_popup_close_hook(&popup, host.proxy.clone());
    let core = popup.webview();
    PENDING_POPUP.with(|p| *p.borrow_mut() = Some(popup));
    Some(core)
}

/// Writes text straight to the Windows clipboard. No shell is involved, so
/// page-controlled text is never interpreted as a command.
fn copy_to_clipboard(owner: HWND, text: &str) {
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return;
        }
        if EmptyClipboard().is_ok() {
            if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
                let dst = GlobalLock(mem) as *mut u16;
                let mut owned_by_system = false;
                if !dst.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                    let _ = GlobalUnlock(mem);
                    owned_by_system =
                        SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0))).is_ok();
                }
                if !owned_by_system {
                    let _ = GlobalFree(Some(mem));
                }
            }
        }
        let _ = CloseClipboard();
    }
}

pub fn run(initial_url: Option<String>) {
    let event_loop = EventLoopBuilder::<EngineEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut prefs: Preferences = store::load_json("settings.json");
    if prefs.onboard_rev < crate::prefs::CURRENT_ONBOARD_REV {
        prefs.welcomed = false;
    }
    let mut session: SessionFile = store::load_json("session.json");
    if session.spaces.is_empty() {
        session = SessionFile::default();
    }
    if prefs.starts_fresh {
        session.tabs.retain(|t| t.pinned);
        let sid = session.active_space_id.clone();
        let blank = Tab::new(&sid, "", false);
        let bid = blank.id.clone();
        session.tabs.push(blank);
        session.active_tab_by_space.insert(sid, bid);
    }
    for t in &mut session.tabs {
        t.is_live = false;
        t.loading = false;
        t.sleeping = !t.is_blank();
        t.memory_mb = None;
    }

    if let Some(u) = initial_url {
        let sid = session.active_space_id.clone();
        let t = Tab::new(&sid, &u, false);
        let tid = t.id.clone();
        session.tabs.push(t);
        session.active_tab_by_space.insert(sid, tid);
    }

    if session.profiles.is_empty() {
        session.profiles.push(Profile::personal());
    }
    prune_archived_tabs(&mut session.archived_tabs, Utc::now().timestamp());

    let active_pid = session
        .spaces
        .iter()
        .find(|s| s.id == session.active_space_id)
        .map(|s| s.profile_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| session.active_profile_id.clone());

    let bookmarks: Vec<Bookmark> = store::load_json(&store::scoped_store_name("bookmarks", &active_pid));
    let mut bookmark_folders: Vec<String> =
        store::load_json(&store::scoped_store_name("bookmark-folders", &active_pid));
    reconcile_bookmark_folders(&mut bookmark_folders, &bookmarks);
    let history: Vec<HistoryEntry> = store::load_json(&store::scoped_store_name("history", &active_pid));
    let downloads: Vec<crate::state::DownloadItem> = store::load_json("downloads.json");
    let hidden: HashMap<String, Vec<Veil>> = store::load_json("hidden.json");
    let site_styles: HashMap<String, String> = store::load_json("styles.json");
    let mut extensions: Vec<ExtensionItem> = store::load_json("extensions.json");
    for e in extensions.iter_mut().filter(|e| !e.removed) {
        if let Ok(info) = inspect_unpacked_extension(Path::new(&e.dir_path)) {
            e.sites = info.sites;
            e.popup_page = info.popup_page;
            e.options_page = info.options_page;
        }
    }
    let browser_sources = Vec::new();
    let proxy_sources = proxy.clone();
    std::thread::spawn(move || {
        let sources = store::discover_browser_sources();
        let _ = proxy_sources.send_event(EngineEvent::SourcesReady(sources));
    });

    let env = create_shared_environment(
        &store::webview_data_dir(),
        prefs.gpu_mode,
        prefs.scrollbars_fade,
        prefs.waits_for_play,
    )
    .expect("Microsoft Edge WebView2 Runtime is required");

    let effective_dark = match prefs.look {
        Look::Light => false,
        Look::Dark => true,
        Look::System => store::windows_prefers_dark(),
    };

    let mut wb = WindowBuilder::new()
        .with_title("Sift")
        .with_min_inner_size(LogicalSize::new(560.0, 420.0))
        .with_decorations(false)
        .with_undecorated_shadow(true)
        .with_resizable(true)
        .with_visible(false);
    wb = wb.with_inner_size(LogicalSize::new(1240.0, 820.0));
    let main_window = wb.build(&event_loop).expect("Failed to create main window");
    set_window_class_bg(&main_window, effective_dark);
    apply_dwm_window_style(&main_window, effective_dark, prefs.glass);

    let proxy_reveal = proxy.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(550));
        let _ = proxy_reveal.send_event(EngineEvent::RevealStartup);
    });

    let theme_image_shared = Arc::new(RwLock::new(prefs.home_tuning.image_path.clone()));
    let img_p1 = theme_image_shared.clone();

    let proxy_chrome = proxy.clone();
    let chrome_wv = WebViewBuilder::new()
        .with_environment(env.clone())
        .with_transparent(prefs.glass)
        .with_devtools(true)
        .with_default_context_menus(false)
        .with_browser_accelerator_keys(false)
        // Its own profile: web extensions must never run inside Sift's own UI.
        .with_profile_name(UI_PROFILE)
        .with_custom_protocol("sift".into(), move |_, req| {
            let p = img_p1.read().ok().and_then(|g| g.clone());
            ui::handle_custom_protocol(req, p.as_deref())
        })
        .with_url("sift://localhost/chrome")
        .with_bounds(App::make_rect(0.0, 0.0, 1240.0, 820.0))
        .with_ipc_handler(move |req| {
            let _ = proxy_chrome.send_event(EngineEvent::ChromeIpc {
                raw: req.body().clone(),
            });
        })
        .build_as_child(&main_window)
        .expect("Failed to create chrome UI");
    set_chrome_transparent(&chrome_wv, prefs.glass, effective_dark);
    set_preferred_color_scheme(
        &chrome_wv,
        if effective_dark { Look::Dark } else { Look::Light },
    );
    attach_accelerator_hook(&chrome_wv, proxy.clone());

    let filter_ctx = Arc::new(RwLock::new(FilterContext {
        shield: Shield::new(
            prefs.shielded,
            prefs.paused_shield_hosts.clone(),
            &prefs.custom_filters,
        ),
        sends_gpc: prefs.sends_privacy_signal,
        tab_urls: HashMap::new(),
    }));

    let _hotkey_manager = if prefs.launcher_on {
        GlobalHotKeyManager::new().ok().and_then(|mgr| {
            let hk = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Space);
            let hk_id = hk.id();
            if mgr.register(hk).is_ok() {
                let proxy_hk = proxy.clone();
                GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
                    if ev.id == hk_id && ev.state == HotKeyState::Pressed {
                        let _ = proxy_hk.send_event(EngineEvent::GlobalHotkeyPressed);
                    }
                }));
                Some(mgr)
            } else {
                None
            }
        })
    } else {
        None
    };

    let proxy_timer = proxy.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(15));
        if proxy_timer.send_event(EngineEvent::WakeTick).is_err() {
            break;
        }
    });

    let mut app = App {
        main_window,
        chrome_wv,
        env,
        proxy,
        filter_ctx,
        tab_wvs: HashMap::new(),
        peek_wv: None,
        peek_url: None,
        popup_wv: None,
        popup_stack: Vec::new(),
        popup_width: DEFAULT_SIGN_IN_WIDTH,
        popup_height: DEFAULT_SIGN_IN_HEIGHT,
        popup_pos: None,
        popup_private: false,
        popup_drag: None,
        prefs,
        session,
        bookmarks,
        bookmark_folders,
        history,
        downloads,
        hidden,
        site_styles,
        extensions,
        closed_tabs: Vec::new(),
        recent_tab_ids: Vec::new(),
        overlay_mode: None,
        overlay_initial_text: String::new(),
        overlay_force_new_tab: false,
        overlay_target_tab_id: None,
        overlay_backdrop_snap: None,
        peek_backdrop_snap: None,
        find_open: false,
        find_count: 0,
        page_ctx_open: false,
        pending_page_ctx: None,
        page_ctx_awaiting: None,
        pending_store_install: None,
        store_install_tab: None,
        browser_sources,
        last_import_summary: None,
        arc_undo_snapshot: None,
        arc_report: None,
        preview_seq: 0,
        overlay_seq: 0,
        pending_previews: HashMap::new(),
        suggest_seq: 0,
        pending_suggest_target: HashMap::new(),
        last_local_suggestions: HashMap::new(),
        fullscreen: false,
        gpu_restart_needed: false,
        site_strip_open: false,
        morph_omni_open: false,
        morph_snap_ready: false,
        pending_split_ratio: None,
        anim_side_w: None,
        anim_start_w: 0.0,
        anim_target_w: 0.0,
        anim_step: 0,
        anim_gen: 0,
        theme_image_shared,
        window_revealed: false,
        last_ram_trim_ts: 0,
        save_dirty: Cell::new(false),
        save_scheduled: Cell::new(false),
        chrome_dirty: Cell::new(false),
        chrome_scheduled: Cell::new(false),
    };

    app.layout_webviews();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { window_id, event, .. } => {
                if window_id == app.main_window.id() {
                    match event {
                        WindowEvent::CloseRequested => {
                            app.flush_save();
                            *control_flow = ControlFlow::Exit;
                        }
                        WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                            app.layout_webviews();
                        }
                        _ => {}
                    }
                }
            }
            Event::UserEvent(ev) => match ev {
                EngineEvent::ChromeIpc { raw } => {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        app.handle_ui_action(val);
                    }
                }
                EngineEvent::PageMessage { tab_id, raw } => app.handle_page_message(&tab_id, &raw),
                EngineEvent::PopupOpened { url, width, height, x, y } => {
                    app.show_popup(url, width, height, x, y)
                }
                EngineEvent::PopupIpc { raw } => app.handle_popup_ipc(&raw),
                EngineEvent::PopupNavigated { url } => {
                    if app.popup_wv.is_some() {
                        if let Ok(mut ctx) = app.filter_ctx.write() {
                            ctx.tab_urls.insert(POPUP_ID.into(), url);
                        }
                    }
                }
                EngineEvent::PopupClosed => app.close_popup(),
                EngineEvent::Accelerator { vk, ctrl, shift, alt } => {
                    app.handle_vk_accelerator(vk, ctrl, shift, alt);
                }
                EngineEvent::PreviewReady { purpose, png_bytes } => match purpose {
                    PreviewPurpose::OverlayBackdrop(seq) => {
                        let data_url = encode_png_data_url(&png_bytes);
                        match app.pending_previews.remove(&seq) {
                            Some(PendingPreview::OverlayBackdrop) => {
                                if app.overlay_mode.is_some() && app.overlay_seq == seq {
                                    app.overlay_backdrop_snap = Some(data_url.clone());
                                    if let Some(t) = app.active_tab_mut() {
                                        t.preview_data = Some(data_url.clone());
                                    }
                                    let lit = serde_json::to_string(&data_url)
                                        .unwrap_or_else(|_| "\"\"".into());
                                    let _ = app.chrome_wv.evaluate_script(&format!(
                                        "window.__setOverlayBackdrop && window.__setOverlayBackdrop({lit});"
                                    ));
                                }
                            }
                            Some(PendingPreview::PageContextMenu) => {
                                if let Some(info) = app.pending_page_ctx.take() {
                                    app.page_ctx_awaiting = Some(seq);
                                    let snap_lit = serde_json::to_string(&data_url)
                                        .unwrap_or_else(|_| "\"\"".into());
                                    let _ = app.chrome_wv.evaluate_script(&format!(
                                        "window.__showPageContextMenu && window.__showPageContextMenu({info}, {snap_lit}, {seq});"
                                    ));
                                }
                            }
                            Some(PendingPreview::PeekBackdrop) => {
                                if app.peek_wv.is_some() {
                                    app.peek_backdrop_snap = Some(data_url.clone());
                                    let lit = serde_json::to_string(&data_url)
                                        .unwrap_or_else(|_| "\"\"".into());
                                    let _ = app.chrome_wv.evaluate_script(&format!(
                                        "window.__setPeekBackdrop && window.__setPeekBackdrop({lit});"
                                    ));
                                }
                            }
                            Some(PendingPreview::MorphBackdrop) => {
                                if app.morph_omni_open {
                                    app.morph_snap_ready = true;
                                    if let Some(t) = app.active_tab_mut() {
                                        t.preview_data = Some(data_url.clone());
                                    }
                                    let lit = serde_json::to_string(&data_url)
                                        .unwrap_or_else(|_| "\"\"".into());
                                    let _ = app.chrome_wv.evaluate_script(&format!(
                                        "window.__setPeekBackdrop && window.__setPeekBackdrop({lit});"
                                    ));
                                    app.layout_webviews();
                                }
                            }
                            None => {}
                        }
                    }
                    PreviewPurpose::TabThumbnail(tid) => {
                        let data_url = encode_png_data_url(&png_bytes);
                        if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tid) {
                            t.preview_data = Some(data_url);
                        }
                    }
                    PreviewPurpose::SaveCapture { title } => {
                        let clean: String = title
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                            .take(36)
                            .collect();
                        let fname = format!("Sift-{clean}-{}.png", Utc::now().format("%Y%m%d-%H%M%S"));
                        let dir = PathBuf::from(&app.prefs.downloads_dir);
                        let _ = std::fs::create_dir_all(&dir);
                        let dest = dir.join(&fname);
                        if std::fs::write(&dest, &png_bytes).is_ok() {
                            app.downloads.insert(
                                0,
                                crate::state::DownloadItem {
                                    id: Uuid::new_v4().to_string(),
                                    filename: fname,
                                    url: app.active_tab().map(|t| t.url.clone()).unwrap_or_default(),
                                    save_path: dest.to_string_lossy().to_string(),
                                    received_bytes: png_bytes.len() as u64,
                                    total_bytes: png_bytes.len() as u64,
                                    state: "completed".into(),
                                    started_at: Utc::now(),
                                },
                            );
                            app.show_toast("Captured PNG to Downloads");
                            app.push_chrome_state();
                            app.save_all();
                        }
                    }
                },
                EngineEvent::SuggestionsReady { seq, items } => {
                    if let Some(target) = app.pending_suggest_target.remove(&seq) {
                        let mut sugs = app.last_local_suggestions.remove(&seq).unwrap_or_default();
                        for phrase in items {
                            if !sugs.iter().any(|s| s.title.eq_ignore_ascii_case(&phrase)) {
                                if let Some(url) = resolve_input(&phrase, &app.prefs, false) {
                                    sugs.push(Suggestion {
                                        kind: "search".into(),
                                        title: phrase,
                                        subtitle: format!("Search with {}", app.prefs.search_engine.title()),
                                        url,
                                        tab_id: None,
                                        command_id: None,
                                        shortcut: None,
                                    });
                                }
                            }
                        }
                        sugs.truncate(9);
                        app.push_suggestions(&target, &sugs);
                    }
                }
                EngineEvent::RssFeedReady { folder_id, items } => {
                    if let Some(f) = app.session.pin_folders.iter_mut().find(|f| f.id == folder_id)
                    {
                        f.feed_items = items;
                    }
                    app.push_chrome_state();
                }
                EngineEvent::SourcesReady(sources) => {
                    app.browser_sources = sources;
                    app.push_chrome_state();
                }
                EngineEvent::TabTitle { tab_id, title } => {
                    if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                        t.unread_count = extract_unread_count(&title);
                        t.title = title;
                    }
                    app.push_chrome_state();
                }
                EngineEvent::TabLoad { tab_id, started, url } => {
                    let mut record_hist: Option<(String, String)> = None;
                    let mut apply_host_zoom: Option<f64> = None;
                    let mut auto_translate = false;
                    if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !url.is_empty() && url != "about:blank" {
                            t.url = url.clone();
                        }
                        t.loading = started;
                        t.progress = if started { 0.45 } else { 1.0 };
                        if !started
                            && !t.private
                            && !t.url.is_empty()
                            && t.url != "about:blank"
                            && !t.is_internal()
                        {
                            record_hist = Some((t.url.clone(), t.display_title()));
                            if t.nav_history.last().map(|s| s.as_str()) != Some(&t.url) {
                                t.nav_history.push(t.url.clone());
                                if t.nav_history.len() > 15 {
                                    t.nav_history.remove(0);
                                }
                            }
                            if let Some(h) = t.host() {
                                if let Some(&z) = app.prefs.site_zooms.get(&h) {
                                    t.zoom = z;
                                    apply_host_zoom = Some(z);
                                }
                                if app.prefs.always_translate_hosts.contains(&h)
                                    && !t.url.contains("translate.google.")
                                    && !t.url.contains("translate.goog")
                                    && app.active_tab_id().as_deref() == Some(&tab_id)
                                {
                                    auto_translate = true;
                                }
                            }
                        }
                    }
                    if let Some(z) = apply_host_zoom {
                        if let Some(wv) = app.tab_wvs.get(&tab_id) {
                            set_zoom(wv, z);
                        }
                    }
                    if auto_translate {
                        app.translate_active_page();
                    }
                    if !started {
                        if let Some(fav) = app.tab_wvs.get(&tab_id).and_then(query_webview_favicon) {
                            if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                                t.favicon_data = Some(fav);
                            }
                        }
                    }
                    if let Some((u, title)) = record_hist {
                        if let Some(h) = app.history.iter_mut().find(|h| h.url == u) {
                            h.title = title;
                            h.visited_at = Utc::now();
                            h.visits += 1;
                        } else {
                            app.history.insert(
                                0,
                                HistoryEntry {
                                    url: u,
                                    title,
                                    visited_at: Utc::now(),
                                    visits: 1,
                                },
                            );
                            if app.history.len() > 2500 {
                                app.history.truncate(2500);
                            }
                        }
                        app.save_all();
                    }
                    app.push_chrome_state();
                }
                EngineEvent::TabHistory { tab_id, url, can_back, can_forward } => {
                    if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !url.is_empty() && url != "about:blank" {
                            t.url = url;
                        }
                        t.can_go_back = can_back;
                        t.can_go_forward = can_forward;
                    }
                    app.push_chrome_state();
                }
                EngineEvent::TabAudio { tab_id, playing } => {
                    if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                        t.playing_audio = playing;
                    }
                    app.push_chrome_state();
                }
                EngineEvent::TabFavicon { tab_id, favicon_url } => {
                    if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == tab_id) {
                        t.favicon_data = Some(favicon_url);
                    }
                    app.push_chrome_state();
                }
                EngineEvent::TabFullscreen { fullscreen } => {
                    app.fullscreen = fullscreen;
                    let dark = app.effective_dark();
                    apply_dwm_window_style(&app.main_window, dark, app.prefs.glass && !fullscreen);
                    set_chrome_transparent(&app.chrome_wv, app.prefs.glass && !fullscreen, dark);
                    app.main_window.set_fullscreen(if fullscreen {
                        Some(tao::window::Fullscreen::Borderless(None))
                    } else {
                        None
                    });
                    app.layout_webviews();
                    app.push_chrome_state();
                }
                EngineEvent::OpenLinkInTab { url, space_id, background } => {
                    let opener = app.active_tab_id();
                    let new_tid = app.open_new_tab(&url, Some(&space_id), false, !background);
                    if let Some(t) = app.session.tabs.iter_mut().find(|t| t.id == new_tid) {
                        t.opener_id = opener;
                    }
                }
                EngineEvent::DownloadStarted { id, url, filename, save_path } => {
                    app.downloads.insert(
                        0,
                        crate::state::DownloadItem {
                            id,
                            filename: filename.clone(),
                            url,
                            save_path,
                            received_bytes: 0,
                            total_bytes: 0,
                            state: "in_progress".into(),
                            started_at: Utc::now(),
                        },
                    );
                    app.show_toast(&format!("Downloading {filename}"));
                    app.push_chrome_state();
                    app.save_all();
                }
                EngineEvent::DownloadFinished { url, path, success } => {
                    if let Some(d) = app
                        .downloads
                        .iter_mut()
                        .find(|d| d.url == url && d.state == "in_progress")
                    {
                        d.state = if success {
                            "completed".into()
                        } else {
                            "interrupted".into()
                        };
                        if let Some(p) = path {
                            d.save_path = p;
                        }
                    }
                    if success {
                        app.show_toast("Download saved");
                    }
                    app.push_chrome_state();
                    app.save_all();
                }
                EngineEvent::GlobalHotkeyPressed => {
                    app.main_window.set_focus();
                    app.open_morph_omni("", true);
                }
                EngineEvent::ExtensionLoaded { item_id, result } => match result {
                    Ok(native_id) => {
                        if let Some(e) = app.extensions.iter_mut().find(|e| e.id == item_id) {
                            e.native_id = native_id;
                            app.push_overlay_state();
                            app.save_all();
                        }
                    }
                    Err(e) => app.report_store_install(&format!("Extension failed to load: {e}")),
                },
                EngineEvent::ExtensionInstallDone {
                    ext_id,
                    name,
                    version,
                    description,
                    dir_path,
                    store_url,
                    error,
                } => {
                    if let Some(err) = error {
                        app.report_store_install(&err);
                    } else if !dir_path.is_empty() {
                        let info = inspect_unpacked_extension(Path::new(&dir_path)).ok();
                            app.extensions.retain(|e| e.id != ext_id);
                        app.extensions.push(ExtensionItem {
                            id: ext_id,
                            native_id: String::new(),
                            name: name.clone(),
                            version,
                            description,
                            dir_path,
                            store_url,
                            enabled: true,
                            allow_private: false,
                            pinned: true,
                            removed: false,
                            sites: info.as_ref().map(|i| i.sites.clone()).unwrap_or_default(),
                            popup_page: info.as_ref().and_then(|i| i.popup_page.clone()),
                            options_page: info.as_ref().and_then(|i| i.options_page.clone()),
                        });
                        app.push_overlay_state();
                        app.save_all();
                            app.sync_all_extensions();
                            app.report_store_install(&format!("Installed extension {name}"));
                    }
                }
                EngineEvent::RevealStartup => app.reveal_window_once(),
                EngineEvent::WakeTick => {
                    app.flush_save();
                    app.on_wake_tick();
                }
                EngineEvent::AnimTick(anim_id) => app.step_animation(anim_id),
                EngineEvent::FlushSave => app.flush_save(),
                EngineEvent::FlushChrome => app.flush_chrome_state(),
            },
            _ => {}
        }
    });
}
