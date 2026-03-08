use tauri::{command, AppHandle, Emitter, Manager, WebviewUrl};
use tauri::webview::NewWindowResponse;
use tauri::{LogicalPosition, LogicalSize};

use crate::state::chrome_height::ChromeHeight;
use crate::state::tab_state::{next_tab_label, TabInfo, TabManager};
use crate::storage::database::Database;

/// Default chrome height in logical pixels (tab bar + toolbar)
/// The actual height is dynamic via ChromeHeight state (changes when bookmarks bar toggles)
const CHROME_HEIGHT: f64 = 76.0;

/// Convert a Tauri app URL (tauri://localhost/settings) back to aero:// format.
/// Returns the original URL if it's not a Tauri app URL.
/// In dev mode the URL is http://localhost:1420/path instead of tauri://localhost/path.
fn to_aero_url(url: &str) -> String {
    // Tauri app URLs look like: tauri://localhost/path or https://tauri.localhost/path
    // In dev mode: http://localhost:1420/path
    let path = if let Some(path) = url.strip_prefix("tauri://localhost") {
        Some(path)
    } else if let Some(path) = url.strip_prefix("https://tauri.localhost") {
        Some(path)
    } else if let Some(path) = url.strip_prefix("http://localhost:1420") {
        Some(path)
    } else {
        None
    };

    if let Some(path) = path {
        let page = path.trim_start_matches('/').trim_end_matches('/');
        // Only convert known internal pages
        if page == "settings" || page == "history" || page == "bookmarks" {
            return format!("aero://{}", page);
        }
    }

    url.to_string()
}

/// Helper: get the content area size (below the chrome)
pub fn get_content_size(app: &AppHandle) -> Result<(f64, f64), String> {
    let window = app.get_window("main").ok_or("Main window not found")?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let width = size.width as f64 / scale;
    let height = size.height as f64 / scale;
    // Use dynamic chrome height if available, fall back to constant
    let chrome_h = app
        .try_state::<ChromeHeight>()
        .map(|ch| ch.get())
        .unwrap_or(CHROME_HEIGHT);
    Ok((width, (height - chrome_h).max(0.0)))
}

/// Get the current chrome height (for positioning content webviews)
pub fn get_chrome_height(app: &AppHandle) -> f64 {
    app.try_state::<ChromeHeight>()
        .map(|ch| ch.get())
        .unwrap_or(CHROME_HEIGHT)
}

/// Destroy an existing tab webview and recreate it with a new URL.
/// Used when navigating between external↔internal origins (can't cross schemes).
/// Keeps the same tab label and state — only the webview is replaced.
/// MUST be async to avoid WebView2 deadlock on Windows.
pub async fn rebuild_tab_webview(
    app: &AppHandle,
    label: &str,
    webview_url: WebviewUrl,
) -> Result<(), String> {
    // Close the existing webview
    if let Some(wv) = app.get_webview(label) {
        wv.close().map_err(|e| e.to_string())?;
    }

    // Small delay to allow WebView2 to clean up
    std::thread::sleep(std::time::Duration::from_millis(50));

    let window = app.get_window("main").ok_or("Main window not found")?;
    let (width, content_height) = get_content_size(app)?;
    let chrome_h = get_chrome_height(app);

    let label_owned = label.to_string();
    let label_for_load = label_owned.clone();
    let app_for_load = app.clone();
    let app_for_new_window = app.clone();

    let webview = tauri::webview::WebviewBuilder::new(&label_owned, webview_url)
        .on_new_window(move |url, _features| {
            let _ = app_for_new_window.emit("open_in_new_tab", url.to_string());
            tauri::webview::NewWindowResponse::Deny
        })
        .on_page_load(move |webview, payload| {
            let loading = match payload.event() {
                tauri::webview::PageLoadEvent::Started => true,
                tauri::webview::PageLoadEvent::Finished => false,
            };

            let tab_manager = app_for_load.state::<TabManager>();
            let url_str = to_aero_url(&payload.url().to_string());
            let label_clone = label_for_load.clone();

            tab_manager.update_tab(&label_clone, |tab| {
                tab.is_loading = loading;
                tab.url = url_str.clone();

                if !loading {
                    if tab.nav_traversing {
                        tab.nav_traversing = false;
                    } else {
                        let current = if tab.nav_pos >= 0 && (tab.nav_pos as usize) < tab.nav_stack.len() {
                            Some(tab.nav_stack[tab.nav_pos as usize].as_str())
                        } else {
                            None
                        };
                        if current != Some(&url_str) {
                            let new_pos = tab.nav_pos + 1;
                            tab.nav_stack.truncate(new_pos as usize);
                            tab.nav_stack.push(url_str.clone());
                            tab.nav_pos = new_pos;
                        }
                    }
                    tab.can_go_back = tab.nav_pos > 0;
                    tab.can_go_forward = (tab.nav_pos as usize) < tab.nav_stack.len() - 1;
                }
            });

            let (can_go_back, can_go_forward) = tab_manager
                .get_tab(&label_clone)
                .map(|t| (t.can_go_back, t.can_go_forward))
                .unwrap_or((false, false));

            let _ = app_for_load.emit("tab_updated", serde_json::json!({
                "label": label_clone,
                "loading": loading,
                "url": url_str,
                "can_go_back": can_go_back,
                "can_go_forward": can_go_forward,
            }));

            // Record history (skip internal pages)
            if !loading
                && !url_str.starts_with("aero://")
                && !url_str.starts_with("about:")
                && !url_str.starts_with("tauri://")
                && !url_str.starts_with("https://tauri.localhost")
            {
                if let Some(db) = app_for_load.try_state::<Database>() {
                    let title = tab_manager
                        .get_tab(&label_clone)
                        .and_then(|t| {
                            if t.title.is_empty() || t.title == "New Tab" {
                                None
                            } else {
                                Some(t.title)
                            }
                        });
                    let _ = db.history_add_visit(&url_str, title.as_deref());
                }
            }

            // Inject helpers when page finishes loading
            if !loading {
                let label_inject = label_clone.clone();
                let _ = webview.eval(&format!(
                    r#"
                    (function() {{
                        if (window.__aeroInjected) return;
                        window.__aeroInjected = true;
                        var label = '{}';
                        function sendTitle() {{
                            window.__TAURI_INTERNALS__?.invoke('__tab_title_update', {{
                                label: label, title: document.title || ''
                            }}).catch(function(){{}});
                        }}
                        sendTitle();
                        var titleObs = new MutationObserver(sendTitle);
                        var titleEl = document.querySelector('title');
                        if (titleEl) titleObs.observe(titleEl, {{ childList: true }});
                        function sendFavicon() {{
                            var link = document.querySelector('link[rel*="icon"]');
                            var faviconUrl = link ? link.href : '';
                            if (!faviconUrl) {{ try {{ faviconUrl = new URL('/favicon.ico', window.location.origin).href; }} catch(e) {{}} }}
                            window.__TAURI_INTERNALS__?.invoke('__tab_favicon_update', {{
                                label: label, favicon: faviconUrl || ''
                            }}).catch(function(){{}});
                        }}
                        sendFavicon();
                        var faviconObs = new MutationObserver(sendFavicon);
                        var headEl = document.querySelector('head');
                        if (headEl) faviconObs.observe(headEl, {{ childList: true, subtree: true }});
                        var statusEl = document.createElement('div');
                        statusEl.id = '__aero_status';
                        statusEl.style.cssText = 'position:fixed;bottom:0;left:0;max-width:50%;padding:2px 8px;background:rgba(38,38,38,0.95);border-top:1px solid rgba(64,64,64,0.8);border-right:1px solid rgba(64,64,64,0.8);border-top-right-radius:4px;color:rgba(163,163,163,1);font-size:12px;font-family:system-ui,sans-serif;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;z-index:2147483647;display:none;pointer-events:none;transition:opacity 0.15s;';
                        document.documentElement.appendChild(statusEl);
                        statusEl.textContent = 'Loading...';
                        statusEl.style.display = 'block';
                        function hideLoading() {{ if (statusEl.textContent === 'Loading...') statusEl.style.display = 'none'; }}
                        if (document.readyState === 'complete') hideLoading();
                        else {{ window.addEventListener('load', hideLoading); setTimeout(hideLoading, 2000); }}
                        var lastHref = '';
                        document.addEventListener('mouseover', function(e) {{
                            var a = e.target.closest('a[href]');
                            var href = a ? a.href : '';
                            if (href !== lastHref) {{ lastHref = href; if (href) {{ statusEl.textContent = href; statusEl.style.display = 'block'; }} else {{ statusEl.style.display = 'none'; }} }}
                        }}, true);
                    }})();
                    "#,
                    label_inject
                ));
            }
        })
        .on_navigation(|_url| true);

    // Determine visibility — only show if this is the active tab
    let tab_manager = app.state::<TabManager>();
    let is_active = tab_manager.get_active_tab().as_deref() == Some(label);

    window
        .add_child(
            webview,
            LogicalPosition::new(0.0, chrome_h),
            LogicalSize::new(width, content_height),
        )
        .map_err(|e| format!("Failed to recreate tab webview: {}", e))?;

    if !is_active {
        if let Some(wv) = app.get_webview(label) {
            let _ = wv.hide();
        }
    }

    Ok(())
}

/// Create a new tab webview and register it in state.
/// MUST be async to avoid WebView2 deadlock on Windows.
#[command]
pub async fn tab_create(
    app: AppHandle,
    url: Option<String>,
) -> Result<TabInfo, String> {
    let label = next_tab_label();
    let url = url.unwrap_or_else(|| "https://www.google.com".to_string());

    let webview_url = if url.starts_with("aero://") {
        // Internal page — map to SvelteKit route
        let page = url.strip_prefix("aero://").unwrap().trim_end_matches('/');
        let route = if page.is_empty() { "/".to_string() } else { format!("/{}", page) };
        WebviewUrl::App(route.into())
    } else if url.starts_with("http://") || url.starts_with("https://") {
        WebviewUrl::External(url.parse().map_err(|e| format!("Invalid URL: {}", e))?)
    } else {
        let full_url = format!("https://{}", url);
        WebviewUrl::External(
            full_url
                .parse()
                .map_err(|e| format!("Invalid URL: {}", e))?,
        )
    };

    let window = app
        .get_window("main")
        .ok_or("Main window not found")?;

    let (width, content_height) = get_content_size(&app)?;

    // Clone for event handlers
    let label_for_load = label.clone();
    let app_for_load = app.clone();

    let app_for_new_window = app.clone();
    let webview = tauri::webview::WebviewBuilder::new(&label, webview_url)
        .on_new_window(move |url, _features| {
            let _ = app_for_new_window.emit("open_in_new_tab", url.to_string());
            NewWindowResponse::Deny
        })
        .on_page_load(move |webview, payload| {
            let loading = match payload.event() {
                tauri::webview::PageLoadEvent::Started => true,
                tauri::webview::PageLoadEvent::Finished => false,
            };

            let tab_manager = app_for_load.state::<TabManager>();
            let url_str = to_aero_url(&payload.url().to_string());
            let label_clone = label_for_load.clone();

            tab_manager.update_tab(&label_clone, |tab| {
                tab.is_loading = loading;
                tab.url = url_str.clone();

                // On page finish: track navigation in nav_stack
                if !loading {
                    if tab.nav_traversing {
                        // This was a back/forward — nav_pos already updated, just clear flag
                        tab.nav_traversing = false;
                    } else {
                        // This is a new navigation (link click, redirect after initial load, etc.)
                        // Only push if URL differs from current stack position
                        let current = if tab.nav_pos >= 0 && (tab.nav_pos as usize) < tab.nav_stack.len() {
                            Some(tab.nav_stack[tab.nav_pos as usize].as_str())
                        } else {
                            None
                        };
                        if current != Some(&url_str) {
                            let new_pos = tab.nav_pos + 1;
                            tab.nav_stack.truncate(new_pos as usize);
                            tab.nav_stack.push(url_str.clone());
                            tab.nav_pos = new_pos;
                        }
                    }
                    tab.can_go_back = tab.nav_pos > 0;
                    tab.can_go_forward = (tab.nav_pos as usize) < tab.nav_stack.len() - 1;
                }
            });

            // Read nav state for the event
            let (can_go_back, can_go_forward) = tab_manager
                .get_tab(&label_clone)
                .map(|t| (t.can_go_back, t.can_go_forward))
                .unwrap_or((false, false));

            let _ = app_for_load.emit("tab_updated", serde_json::json!({
                "label": label_clone,
                "loading": loading,
                "url": url_str,
                "can_go_back": can_go_back,
                "can_go_forward": can_go_forward,
            }));

            // Record page visit in history (skip internal and blank pages)
            if !loading
                && !url_str.starts_with("aero://")
                && !url_str.starts_with("about:")
                && !url_str.starts_with("tauri://")
                && !url_str.starts_with("https://tauri.localhost")
            {
                if let Some(db) = app_for_load.try_state::<Database>() {
                    let title = tab_manager
                        .get_tab(&label_clone)
                        .and_then(|t| {
                            if t.title.is_empty() || t.title == "New Tab" {
                                None
                            } else {
                                Some(t.title)
                            }
                        });
                    let _ = db.history_add_visit(&url_str, title.as_deref());
                }
            }

            // When page finishes loading, inject Aero helpers (title + hover)
            if !loading {
                let label_inject = label_clone.clone();
                let _ = webview.eval(&format!(
                    r#"
                    (function() {{
                        if (window.__aeroInjected) return;
                        window.__aeroInjected = true;
                        var label = '{}';

                        // --- Title detection ---
                        function sendTitle() {{
                            window.__TAURI_INTERNALS__?.invoke('__tab_title_update', {{
                                label: label,
                                title: document.title || ''
                            }}).catch(function(){{}});
                        }}
                        sendTitle();
                        var titleObs = new MutationObserver(sendTitle);
                        var titleEl = document.querySelector('title');
                        if (titleEl) {{
                            titleObs.observe(titleEl, {{ childList: true }});
                        }}

                        // --- Favicon detection ---
                        function sendFavicon() {{
                            var link = document.querySelector('link[rel*="icon"]');
                            var faviconUrl = link ? link.href : '';
                            if (!faviconUrl) {{
                                try {{
                                    faviconUrl = new URL('/favicon.ico', window.location.origin).href;
                                }} catch(e) {{}}
                            }}
                            window.__TAURI_INTERNALS__?.invoke('__tab_favicon_update', {{
                                label: label,
                                favicon: faviconUrl || ''
                            }}).catch(function(){{}});
                        }}
                        sendFavicon();
                        var faviconObs = new MutationObserver(sendFavicon);
                        var headEl = document.querySelector('head');
                        if (headEl) {{
                            faviconObs.observe(headEl, {{ childList: true, subtree: true }});
                        }}

                        // --- Link hover status bar ---
                        var statusEl = document.createElement('div');
                        statusEl.id = '__aero_status';
                        statusEl.style.cssText = 'position:fixed;bottom:0;left:0;max-width:50%;padding:2px 8px;background:rgba(38,38,38,0.95);border-top:1px solid rgba(64,64,64,0.8);border-right:1px solid rgba(64,64,64,0.8);border-top-right-radius:4px;color:rgba(163,163,163,1);font-size:12px;font-family:system-ui,sans-serif;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;z-index:2147483647;display:none;pointer-events:none;transition:opacity 0.15s;';
                        document.documentElement.appendChild(statusEl);

                        // Show loading text, then hide once page is fully loaded
                        statusEl.textContent = 'Loading...';
                        statusEl.style.display = 'block';
                        function hideLoading() {{
                            if (statusEl.textContent === 'Loading...') {{
                                statusEl.style.display = 'none';
                            }}
                        }}
                        if (document.readyState === 'complete') {{
                            hideLoading();
                        }} else {{
                            window.addEventListener('load', hideLoading);
                            // Fallback: hide after 2s even if load doesn't fire
                            setTimeout(hideLoading, 2000);
                        }}

                        var lastHref = '';
                        document.addEventListener('mouseover', function(e) {{
                            var a = e.target.closest('a[href]');
                            var href = a ? a.href : '';
                            if (href !== lastHref) {{
                                lastHref = href;
                                if (href) {{
                                    statusEl.textContent = href;
                                    statusEl.style.display = 'block';
                                }} else {{
                                    statusEl.style.display = 'none';
                                }}
                            }}
                        }}, true);
                    }})();
                    "#,
                    label_inject
                ));
            }
        })
        .on_navigation(|_url| true);

    window
        .add_child(
            webview,
            LogicalPosition::new(0.0, get_chrome_height(&app)),
            LogicalSize::new(width, content_height),
        )
        .map_err(|e| format!("Failed to create tab webview: {}", e))?;

    let tab_info = TabInfo {
        label: label.clone(),
        url: url.clone(),
        title: "New Tab".to_string(),
        is_loading: true,
        favicon: None,
        can_go_back: false,
        can_go_forward: false,
        nav_stack: Vec::new(),
        nav_pos: -1,
        nav_traversing: false,
    };

    let tab_manager = app.state::<TabManager>();
    tab_manager.add_tab(tab_info.clone());

    // Hide all other tabs and show this one
    let all_labels = tab_manager.get_tab_labels();
    for l in &all_labels {
        if let Some(wv) = app.get_webview(l) {
            if *l == label {
                let _ = wv.show();
            } else {
                let _ = wv.hide();
            }
        }
    }
    tab_manager.set_active_tab(Some(label.clone()));

    let _ = app.emit("tab_created", &tab_info);

    Ok(tab_info)
}

/// Close a tab and its webview. Opens a new tab if this was the last one.
#[command]
pub async fn tab_close(app: AppHandle, label: String) -> Result<(), String> {
    let tab_manager = app.state::<TabManager>();

    let adjacent = tab_manager.get_adjacent_tab(&label);
    let was_active = tab_manager.get_active_tab() == Some(label.clone());

    tab_manager.remove_tab(&label);

    if let Some(webview) = app.get_webview(&label) {
        webview.close().map_err(|e| e.to_string())?;
    }

    let _ = app.emit("tab_closed", serde_json::json!({ "label": label }));

    if was_active {
        if let Some(next_label) = adjacent {
            let all_labels = tab_manager.get_tab_labels();
            for l in &all_labels {
                if let Some(wv) = app.get_webview(l) {
                    if *l == next_label {
                        let _ = wv.show();
                    } else {
                        let _ = wv.hide();
                    }
                }
            }
            tab_manager.set_active_tab(Some(next_label.clone()));
            if let Some(tab) = tab_manager.get_tab(&next_label) {
                let _ = app.emit("tab_activated", &tab);
            }
        } else {
            tab_create(app.clone(), None).await?;
        }
    }

    Ok(())
}

/// Switch the active/visible tab
#[command]
pub async fn tab_set_active(app: AppHandle, label: String) -> Result<(), String> {
    let tab_manager = app.state::<TabManager>();

    if tab_manager.get_tab(&label).is_none() {
        return Err(format!("Tab {} not found", label));
    }

    let all_labels = tab_manager.get_tab_labels();
    for l in &all_labels {
        if let Some(wv) = app.get_webview(l) {
            if *l == label {
                wv.show().map_err(|e| e.to_string())?;
            } else {
                wv.hide().map_err(|e| e.to_string())?;
            }
        }
    }

    tab_manager.set_active_tab(Some(label.clone()));

    if let Some(tab) = tab_manager.get_tab(&label) {
        let _ = app.emit("tab_activated", &tab);
    }

    Ok(())
}

/// Get all open tabs
#[command]
pub fn tab_get_all(app: AppHandle) -> Result<Vec<TabInfo>, String> {
    let tab_manager = app.state::<TabManager>();
    Ok(tab_manager.get_all_tabs())
}

/// Get the currently active tab label
#[command]
pub fn tab_get_active(app: AppHandle) -> Result<Option<String>, String> {
    let tab_manager = app.state::<TabManager>();
    Ok(tab_manager.get_active_tab())
}

/// Resize all content webviews to fit current window size.
/// Called when the window is resized.
#[command]
pub fn tab_resize_all(app: AppHandle) -> Result<(), String> {
    let tab_manager = app.state::<TabManager>();
    let (width, content_height) = get_content_size(&app)?;

    let chrome_h = get_chrome_height(&app);
    for label in tab_manager.get_tab_labels() {
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.set_position(LogicalPosition::new(0.0, chrome_h));
            let _ = wv.set_size(LogicalSize::new(width, content_height));
        }
    }

    Ok(())
}

/// Duplicate a tab — creates a new tab with the same URL.
#[command]
pub async fn tab_duplicate(app: AppHandle, label: String) -> Result<TabInfo, String> {
    let tab_manager = app.state::<TabManager>();
    let tab = tab_manager.get_tab(&label).ok_or("Tab not found")?;
    tab_create(app, Some(tab.url)).await
}

/// Internal command: receive title updates from content webviews via JS injection.
/// Not called directly by frontend UI — called from injected JS in content webviews.
#[command]
pub fn __tab_title_update(app: AppHandle, label: String, title: String) -> Result<(), String> {
    let tab_manager = app.state::<TabManager>();
    tab_manager.update_tab(&label, |tab| {
        tab.title = title.clone();
    });

    let _ = app.emit("tab_updated", serde_json::json!({
        "label": label,
        "title": title,
    }));

    Ok(())
}

/// Internal command: receive favicon updates from content webviews via JS injection.
#[command]
pub fn __tab_favicon_update(app: AppHandle, label: String, favicon: String) -> Result<(), String> {
    let tab_manager = app.state::<TabManager>();

    let favicon_opt = if favicon.is_empty() || !favicon.starts_with("http") {
        None
    } else {
        Some(favicon.clone())
    };

    tab_manager.update_tab(&label, |tab| {
        tab.favicon = favicon_opt.clone();
    });

    let _ = app.emit("tab_updated", serde_json::json!({
        "label": label,
        "favicon": favicon_opt,
    }));

    Ok(())
}

/// Reorder a tab to a new position in the tab list
#[command]
pub fn tab_reorder(
    app: AppHandle,
    label: String,
    new_index: usize,
) -> Result<(), String> {
    let tab_manager = app.state::<TabManager>();

    let mut tabs = tab_manager.tabs.lock().unwrap();

    let old_index = tabs.iter()
        .position(|t| t.label == label)
        .ok_or("Tab not found")?;

    if new_index >= tabs.len() {
        return Err("Invalid index".to_string());
    }

    let tab = tabs.remove(old_index);
    tabs.insert(new_index, tab);

    drop(tabs);

    let _ = app.emit("tab_reordered", serde_json::json!({
        "label": label,
        "old_index": old_index,
        "new_index": new_index,
    }));

    Ok(())
}

/// Show a native popup context menu as a separate borderless window on top of everything.
/// Uses anchor-based navigation for menu item clicks (no __TAURI_INTERNALS__ needed).
/// Auto-closes on focus loss, main window move, or Escape.
/// MUST be async to avoid WebView2 deadlock on Windows.
#[command]
pub async fn show_context_menu(
    app: AppHandle,
    x: f64,
    y: f64,
    tab_label: String,
    items: Vec<serde_json::Value>,
) -> Result<(), String> {
    // Close any existing context menu popup
    close_context_menu(app.clone())?;

    // Get the main window's screen position so we can place the popup relative to it
    let main_window = app.get_window("main").ok_or("Main window not found")?;
    let main_pos = main_window.outer_position().map_err(|e| e.to_string())?;
    let scale = main_window.scale_factor().map_err(|e| e.to_string())?;

    // outer_position returns physical pixels, convert to logical and add click offset
    let screen_x = (main_pos.x as f64 / scale) + x;
    let screen_y = (main_pos.y as f64 / scale) + y;

    // Build the menu HTML — menu items use onclick + window.location to trigger
    // on_navigation interception, avoiding WebView2's built-in link hover tooltip
    // The menu div has no border-radius — the window IS the menu, no gaps
    let mut menu_html = String::from(
        r#"<!DOCTYPE html><html><head><style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        html, body { background: #262626; overflow: hidden; margin: 0; height: 100%; }
        .menu { background: #262626; border: 1px solid #404040; border-radius: 6px;
                padding: 4px 0; font-family: system-ui, -apple-system, sans-serif;
                min-height: 100%; }
        .item { padding: 6px 12px; color: #d4d4d4; font-size: 13px;
                cursor: pointer; user-select: none; white-space: nowrap; }
        .item:hover { background: #404040; }
        .sep { margin: 4px 0; border-top: 1px solid #404040; }
        </style></head><body><div class="menu">"#,
    );

    for item in &items {
        if item.get("separator").and_then(|v| v.as_bool()).unwrap_or(false) {
            menu_html.push_str(r#"<div class="sep"></div>"#);
        } else {
            let label = item.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let action = item.get("action").and_then(|v| v.as_str()).unwrap_or("");
            menu_html.push_str(&format!(
                r#"<div class="item" onclick="window.location='aero://action/{}';">{}</div>"#,
                action, label
            ));
        }
    }

    menu_html.push_str("</div></body></html>");

    // Measure menu size:
    // Each item: 6px top pad + 13px font + 6px bottom pad = 25px
    // Each separator: 4px top margin + 1px border + 4px bottom margin = 9px
    // Menu: 1px border top + 4px padding top + items + 4px padding bottom + 1px border bottom = +10px
    let item_count = items.iter().filter(|i| !i.get("separator").and_then(|v| v.as_bool()).unwrap_or(false)).count();
    let sep_count = items.len() - item_count;
    let menu_height = (item_count as f64 * 25.0) + (sep_count as f64 * 9.0) + 24.0;
    let menu_width = 200.0;

    // Create a borderless, always-on-top popup window
    let app_for_focus = app.clone();
    let popup = tauri::window::WindowBuilder::new(&app, "ctx-menu")
        .title("")
        .inner_size(menu_width, menu_height)
        .position(screen_x, screen_y)
        .decorations(false)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .focused(true)
        .transparent(true)
        .build()
        .map_err(|e| format!("Failed to create context menu window: {}", e))?;

    // Auto-close popup when it loses focus (click outside)
    popup.on_window_event(move |event| {
        if let tauri::WindowEvent::Focused(false) = event {
            if let Some(w) = app_for_focus.get_window("ctx-menu") {
                let _ = w.close();
            }
        }
    });

    // Build the webview with navigation interception for menu actions
    let webview_url = WebviewUrl::External(
        "about:blank".parse().map_err(|e| format!("Invalid URL: {}", e))?
    );

    let tab_label_clone = tab_label.clone();
    let app_for_nav = app.clone();
    let webview = tauri::webview::WebviewBuilder::new("ctx-menu-wv", webview_url)
        .transparent(true)
        .auto_resize()
        .on_navigation(move |url| {
            let url_str = url.to_string();
            // Intercept aero://action/* URLs — these are menu item clicks
            if url_str.starts_with("aero://action/") {
                let action = url_str.trim_start_matches("aero://action/").to_string();
                // Close the popup
                if let Some(w) = app_for_nav.get_window("ctx-menu") {
                    let _ = w.close();
                }
                // Emit the action event to the UI webview
                let _ = app_for_nav.emit("context_menu_action", serde_json::json!({
                    "tab_label": tab_label_clone,
                    "action": action,
                }));
                return false; // Block the navigation
            }
            // Allow about:blank
            url_str == "about:blank" || url_str == "about:blank/"
        });

    popup
        .add_child(
            webview,
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(menu_width, menu_height),
        )
        .map_err(|e| format!("Failed to add context menu webview: {}", e))?;

    // Inject the menu HTML into the webview
    if let Some(wv) = app.get_webview("ctx-menu-wv") {
        let escaped = menu_html.replace('\\', "\\\\").replace('`', "\\`");
        let _ = wv.eval(&format!("document.open();document.write(`{}`);document.close();", escaped));
    }

    Ok(())
}

/// Close the context menu popup window
#[command]
pub fn close_context_menu(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_window("ctx-menu") {
        let _ = window.close();
    }
    Ok(())
}

/// Show address bar autocomplete suggestions as a popup window on top of everything.
/// Uses the same popup window pattern as context menus — separate borderless OS window.
/// The popup is unfocused so the address bar retains keyboard input.
/// MUST be async to avoid WebView2 deadlock on Windows.
#[command]
pub async fn show_suggestions_popup(
    app: AppHandle,
    items: Vec<serde_json::Value>,
    selected_index: i32,
) -> Result<(), String> {
    // Close any existing suggestions popup
    close_suggestions_popup(app.clone())?;

    if items.is_empty() {
        return Ok(());
    }

    // Position: below the toolbar, spanning most of the window width
    let main_window = app.get_window("main").ok_or("Main window not found")?;
    let main_pos = main_window.outer_position().map_err(|e| e.to_string())?;
    let main_size = main_window.inner_size().map_err(|e| e.to_string())?;
    let scale = main_window.scale_factor().map_err(|e| e.to_string())?;

    let window_width = main_size.width as f64 / scale;
    let chrome_h = get_chrome_height(&app);

    // Popup position: below chrome, with padding to align with address bar
    // Address bar has: NavigationControls (~120px) + gap + AddressBar (flex-1)
    // Simplified: offset from left by ~120px, extend to ~right edge minus padding
    let pad_left = 120.0;
    let pad_right = 8.0;
    let popup_width = (window_width - pad_left - pad_right).max(200.0);
    let screen_x = (main_pos.x as f64 / scale) + pad_left;
    let screen_y = (main_pos.y as f64 / scale) + chrome_h;

    // Account for window title bar offset (outer vs inner position difference)
    // outer_position gives the window frame position; we need content area
    let outer_size = main_window.outer_size().map_err(|e| e.to_string())?;
    let title_bar_height = (outer_size.height as f64 - main_size.height as f64) / scale;
    let screen_y = screen_y + title_bar_height;

    // Each suggestion: title line + URL line + padding = ~42px, plus 2px border
    let item_height = 42.0;
    let popup_height = (items.len() as f64 * item_height) + 2.0;

    // Build suggestion HTML
    let mut html = String::from(
        r#"<!DOCTYPE html><html><head><style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        html, body { background: #262626; overflow: hidden; margin: 0; height: 100%; }
        .list { background: #262626; border: 1px solid #404040; border-radius: 6px;
                font-family: system-ui, -apple-system, sans-serif; min-height: 100%; }
        .item { padding: 6px 12px; cursor: pointer; user-select: none; }
        .item:hover, .item.selected { background: #404040; }
        .title { color: #d4d4d4; font-size: 13px; white-space: nowrap;
                 overflow: hidden; text-overflow: ellipsis; }
        .url { color: #737373; font-size: 11px; white-space: nowrap;
               overflow: hidden; text-overflow: ellipsis; }
        </style></head><body><div class="list">"#,
    );

    for (i, item) in items.iter().enumerate() {
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let display_title = if title.is_empty() { url } else { title };
        let selected = if i as i32 == selected_index { " selected" } else { "" };
        html.push_str(&format!(
            r#"<div class="item{}" onclick="window.location='aero://suggestion/{}';">
                <div class="title">{}</div>
                <div class="url">{}</div>
            </div>"#,
            selected,
            i,
            html_escape(display_title),
            html_escape(url),
        ));
    }

    html.push_str("</div></body></html>");

    // Store items for later retrieval when a suggestion is clicked
    // We'll encode the URLs in the navigation interception
    let items_clone = items.clone();

    // Create popup window — unfocused so address bar keeps keyboard input
    let popup = tauri::window::WindowBuilder::new(&app, "suggestions")
        .title("")
        .inner_size(popup_width, popup_height)
        .position(screen_x, screen_y)
        .decorations(false)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .focused(false)
        .transparent(true)
        .build()
        .map_err(|e| format!("Failed to create suggestions window: {}", e))?;

    // Close popup when main window moves or resizes
    let app_for_move = app.clone();
    popup.on_window_event(move |event| {
        match event {
            tauri::WindowEvent::Focused(true) => {
                // If popup somehow gets focus, push it back to the address bar
                if let Some(ui) = app_for_move.get_webview("browser-ui") {
                    let _ = ui.set_focus();
                }
            }
            _ => {}
        }
    });

    // Build webview with navigation interception for suggestion clicks
    let webview_url = WebviewUrl::External(
        "about:blank".parse().map_err(|e| format!("Invalid URL: {}", e))?
    );

    let app_for_nav = app.clone();
    let webview = tauri::webview::WebviewBuilder::new("suggestions-wv", webview_url)
        .transparent(true)
        .auto_resize()
        .on_navigation(move |url| {
            let url_str = url.to_string();
            if url_str.starts_with("aero://suggestion/") {
                let index_str = url_str.trim_start_matches("aero://suggestion/");

                if index_str == "close" {
                    // Escape pressed in popup
                    if let Some(w) = app_for_nav.get_window("suggestions") {
                        let _ = w.close();
                    }
                    return false;
                }

                if let Ok(index) = index_str.parse::<usize>() {
                    if let Some(item) = items_clone.get(index) {
                        let selected_url = item.get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        // Close popup
                        if let Some(w) = app_for_nav.get_window("suggestions") {
                            let _ = w.close();
                        }
                        // Emit event with the selected URL
                        let _ = app_for_nav.emit("suggestion_selected", serde_json::json!({
                            "url": selected_url,
                        }));
                    }
                }
                return false;
            }
            url_str == "about:blank" || url_str == "about:blank/"
        });

    popup
        .add_child(
            webview,
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(popup_width, popup_height),
        )
        .map_err(|e| format!("Failed to add suggestions webview: {}", e))?;

    // Inject HTML
    if let Some(wv) = app.get_webview("suggestions-wv") {
        let escaped = html.replace('\\', "\\\\").replace('`', "\\`");
        let _ = wv.eval(&format!("document.open();document.write(`{}`);document.close();", escaped));
    }

    Ok(())
}

/// Update the selected suggestion in the popup without recreating it.
/// Much faster than closing and reopening the window.
#[command]
pub fn update_suggestions_selection(app: AppHandle, selected_index: i32) -> Result<(), String> {
    if let Some(wv) = app.get_webview("suggestions-wv") {
        let _ = wv.eval(&format!(
            r#"
            document.querySelectorAll('.item').forEach((el, i) => {{
                el.classList.toggle('selected', i === {});
            }});
            "#,
            selected_index
        ));
    }
    Ok(())
}

/// Close the suggestions popup window
#[command]
pub fn close_suggestions_popup(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_window("suggestions") {
        let _ = window.close();
    }
    Ok(())
}

/// Simple HTML escaping for user-generated content in popup HTML
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Focus the browser-ui webview (used when global shortcuts need to interact with UI)
#[command]
pub fn ui_focus(app: AppHandle) -> Result<(), String> {
    let webview = app
        .get_webview("browser-ui")
        .ok_or("browser-ui webview not found")?;
    webview.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

/// Resize the browser-ui webview height (e.g. to show context menus below the 76px chrome)
#[command]
pub fn ui_set_height(app: AppHandle, height: f64) -> Result<(), String> {
    let webview = app
        .get_webview("browser-ui")
        .ok_or("browser-ui webview not found")?;

    let window = app.get_window("main").ok_or("Main window not found")?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let width = size.width as f64 / scale;

    webview
        .set_size(LogicalSize::new(width, height))
        .map_err(|e| e.to_string())?;
    Ok(())
}
