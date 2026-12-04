use super::{
    browser_sync::{
        self, BrowserSubscriptionStatus, DEFAULT_PANEL_URL, LOGIN_WINDOW_LABEL, WORKER_WINDOW_LABEL, WebviewLocator,
        keys_match, normalize_subscription_url,
    },
    dirs, server,
};
use anyhow::Result;
use clash_verge_logging::{Type, logging};
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tauri::{Manager as _, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent, webview::PageLoadEvent};
use tokio::sync::mpsc;

const REPORT_HOST: &str = "cv-sync.invalid";
const REPORT_PATH: &str = "/report";
const WEBVIEW_PROFILE_DIR: &str = "webview-sync-profile";

static WEBVIEW_RUN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CHECKING: AtomicBool = AtomicBool::new(false);
static SCHEDULER_STARTED: AtomicBool = AtomicBool::new(false);

struct CheckingGuard;

impl CheckingGuard {
    fn acquire() -> Self {
        CHECKING.store(true, Ordering::Release);
        Self
    }
}

impl Drop for CheckingGuard {
    fn drop(&mut self) {
        CHECKING.store(false, Ordering::Release);
    }
}

pub(crate) fn is_checking() -> bool {
    CHECKING.load(Ordering::Acquire)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WebviewMessage {
    Picked {
        selector: String,
        field: String,
    },
    Extracted {
        url: String,
    },
    Status {
        status: String,
        #[serde(default)]
        detail: Option<String>,
    },
}

fn webview_data_dir() -> Result<PathBuf> {
    let dir = dirs::preinit_app_data_dir()?.join(WEBVIEW_PROFILE_DIR);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

fn parse_report_url(url: &Url, expected_nonce: &str) -> Option<WebviewMessage> {
    if url.scheme() != "https" || url.host_str() != Some(REPORT_HOST) || url.path() != REPORT_PATH {
        return None;
    }
    let mut nonce = None;
    let mut payload = None;
    for (k, v) in url.query_pairs() {
        if k == "nonce" {
            nonce = Some(v.into_owned());
        } else if k == "payload" {
            payload = Some(v.into_owned());
        }
    }
    let provided = nonce?;
    if !verify_report_nonce(&provided, expected_nonce) {
        return None;
    }
    serde_json::from_str::<WebviewMessage>(&payload?).ok()
}

fn build_navigation_filter(
    nonce: String,
    tx: mpsc::UnboundedSender<WebviewMessage>,
    extract_scheme: bool,
) -> impl Fn(&Url) -> bool + Send + 'static {
    move |url: &Url| {
        if url.scheme() == "https" && url.host_str() == Some(REPORT_HOST) {
            if let Some(msg) = parse_report_url(url, &nonce) {
                let _ = tx.send(msg);
            }
            return false;
        }
        if matches!(url.scheme(), "clash" | "clash-verge" | "clashmeta") {
            if extract_scheme && let Ok(unwrapped) = normalize_subscription_url(url.as_str()) {
                let _ = tx.send(WebviewMessage::Extracted { url: unwrapped });
            }
            return false;
        }
        matches!(url.scheme(), "https" | "about")
    }
}

async fn destroy_window_and_wait(label: &str) {
    let app_handle = crate::core::handle::Handle::app_handle();
    if let Some(win) = app_handle.get_webview_window(label) {
        let _ = win.destroy();
    }
    for _ in 0..20 {
        if app_handle.get_webview_window(label).is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(target_os = "linux")]
fn configure_direct_webview_and_load(win: &tauri::WebviewWindow, target_url: &str) {
    use webkit2gtk::{NetworkProxyMode, WebViewExt as _, WebsiteDataManagerExt as _};
    let target = target_url.to_string();
    let _ = win.with_webview(move |platform_webview| {
        let webview = platform_webview.inner();
        if let Some(dm) = webview.website_data_manager() {
            dm.set_network_proxy_settings(NetworkProxyMode::NoProxy, None);
        }
        webview.connect_load_failed(|_view, _event, uri, err| {
            logging!(warn, Type::Setup, "内置同步 WebView 加载失败 ({uri}): {err}");
            false
        });
        webview.connect_load_failed_with_tls_errors(|_view, uri, _cert, errors| {
            logging!(warn, Type::Setup, "内置同步 WebView TLS 错误 ({uri}): {errors:?}");
            false
        });
        webview.load_uri(&target);
    });
}

#[cfg(not(target_os = "linux"))]
fn configure_direct_webview_and_load(win: &tauri::WebviewWindow, target_url: &str) {
    if let Ok(url) = Url::parse(target_url) {
        let _ = win.navigate(url);
    }
}

pub(crate) async fn open_setup_window(uid: String) -> Result<()> {
    browser_sync::ensure_webview_binding(&uid).await?;
    let app_handle = crate::core::handle::Handle::app_handle();
    if let Some(existing) = app_handle.get_webview_window(LOGIN_WINDOW_LABEL) {
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }

    let _guard = WEBVIEW_RUN_LOCK.lock().await;
    destroy_window_and_wait(WORKER_WINDOW_LABEL).await;
    let nonce = server::random_token()?;
    let data_dir = webview_data_dir()?;
    let blank_url = Url::parse("about:blank")?;
    let script = build_picker_script(&nonce);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let nav_filter = build_navigation_filter(nonce, tx.clone(), false);

    let win = WebviewWindowBuilder::new(app_handle, LOGIN_WINDOW_LABEL, WebviewUrl::External(blank_url))
        .title("iKuuu 登录与链接定位 - Clash Verge")
        .inner_size(1100.0, 760.0)
        .center()
        .decorations(true)
        .visible(true)
        .data_directory(data_dir)
        .initialization_script(&script)
        .on_navigation(nav_filter)
        .on_page_load(|_win, payload| {
            let stage = match payload.event() {
                PageLoadEvent::Started => "started",
                PageLoadEvent::Finished => "finished",
            };
            logging!(debug, Type::Setup, "内置登录窗口页面加载({stage}): {}", payload.url());
        })
        .build()
        .map_err(|e| anyhow::anyhow!("failed to open login window: {e}"))?;

    configure_direct_webview_and_load(&win, DEFAULT_PANEL_URL);

    win.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            let _ = tx.send(WebviewMessage::Status {
                status: "window_closed".to_string(),
                detail: None,
            });
        }
    });

    crate::process::AsyncHandler::spawn(move || async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                WebviewMessage::Picked { selector, field } => {
                    let locator = WebviewLocator { selector, field };
                    if let Err(err) = browser_sync::save_webview_locator(&uid, locator).await {
                        logging!(warn, Type::Setup, "保存内置 WebView 定位失败: {err:#}");
                        continue;
                    }
                    destroy_window_and_wait(LOGIN_WINDOW_LABEL).await;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    if let Err(err) = check_now(uid.clone()).await {
                        logging!(warn, Type::Setup, "首次只读核验失败: {err:#}");
                    }
                    break;
                }
                WebviewMessage::Status { status, .. } if status == "window_closed" => break,
                _ => {}
            }
        }
    });
    Ok(())
}

pub(crate) async fn check_now(uid: String) -> Result<BrowserSubscriptionStatus> {
    let app_handle = crate::core::handle::Handle::app_handle();
    if app_handle.get_webview_window(LOGIN_WINDOW_LABEL).is_some() {
        return browser_sync::status(&uid).await;
    }

    let _run_guard = WEBVIEW_RUN_LOCK.lock().await;
    let _checking_guard = CheckingGuard::acquire();
    let locator = browser_sync::get_webview_locator(&uid).await?;
    let nonce = server::random_token()?;
    let data_dir = webview_data_dir()?;
    let blank_url = Url::parse("about:blank")?;
    let script = build_worker_script(&nonce, &locator)?;

    destroy_window_and_wait(WORKER_WINDOW_LABEL).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let nav_filter = build_navigation_filter(nonce, tx.clone(), true);

    let win = WebviewWindowBuilder::new(app_handle, WORKER_WINDOW_LABEL, WebviewUrl::External(blank_url))
        .title("Clash Verge Sync Worker")
        .inner_size(1024.0, 768.0)
        .decorations(false)
        .visible(false)
        .skip_taskbar(true)
        .focused(false)
        .data_directory(data_dir)
        .initialization_script(&script)
        .on_navigation(nav_filter)
        .on_page_load(|_win, payload| {
            let stage = match payload.event() {
                PageLoadEvent::Started => "started",
                PageLoadEvent::Finished => "finished",
            };
            logging!(debug, Type::Setup, "后台检查窗口页面加载({stage}): {}", payload.url());
        })
        .build()
        .map_err(|e| anyhow::anyhow!("failed to start sync worker window: {e}"))?;

    configure_direct_webview_and_load(&win, DEFAULT_PANEL_URL);

    win.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            let _ = tx.send(WebviewMessage::Status {
                status: "window_closed".to_string(),
                detail: None,
            });
        }
    });

    let outcome = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;
    destroy_window_and_wait(WORKER_WINDOW_LABEL).await;

    match outcome {
        Ok(Some(WebviewMessage::Extracted { url })) => {
            let _ = browser_sync::reconcile_from_webview(&uid, &url).await;
        }
        Ok(Some(WebviewMessage::Status { status, detail })) => {
            if let Some(d) = detail
                && status != "window_closed"
            {
                logging!(info, Type::Setup, "后台检查状态 {status}: {d}");
            }
            let label = if status == "window_closed" { "timeout" } else { &status };
            let _ = browser_sync::record_webview_outcome(&uid, label).await;
        }
        Ok(Some(WebviewMessage::Picked { .. })) | Ok(None) | Err(_) => {
            let _ = browser_sync::record_webview_outcome(&uid, "timeout").await;
        }
    }

    drop(_checking_guard);
    browser_sync::status(&uid).await
}

pub(crate) fn start_scheduler() {
    if SCHEDULER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::process::AsyncHandler::spawn(|| async {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if crate::core::handle::Handle::global().is_exiting() {
                break;
            }
            if is_checking()
                || crate::core::handle::Handle::app_handle()
                    .get_webview_window(LOGIN_WINDOW_LABEL)
                    .is_some()
            {
                continue;
            }
            let Ok(uids) = browser_sync::due_webview_uids().await else {
                continue;
            };
            for uid in uids {
                if crate::core::handle::Handle::global().is_exiting() {
                    break;
                }
                if let Err(err) = check_now(uid).await {
                    logging!(debug, Type::Setup, "定时内置订阅检查失败: {err:#}");
                }
            }
        }
    });
}

pub(crate) fn verify_report_nonce(provided: &str, expected: &str) -> bool {
    if provided.len() != expected.len() || provided.len() != 64 {
        return false;
    }
    if let (Some(a), Some(b)) = (decode_hex32(provided), decode_hex32(expected)) {
        return keys_match(&a, &b);
    }
    false
}

fn decode_hex32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[idx] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

fn build_picker_script(nonce: &str) -> String {
    let nonce_json = serde_json::to_string(nonce).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  if (window.top !== window || location.origin !== 'https://ikuuu.top') return;
  if (window.__cvPickerReady) return;
  window.__cvPickerReady = true;
  const NONCE = {nonce_json};
  const transientClasses = new Set([
    'show', 'open', 'active', 'hover', 'focus', 'focused', 'selected',
    'visible', 'collapsed', 'collapsing', 'dropdown-menu-show',
    'is-open', 'is-active', 'is-focused', 'is-hovered'
  ]);
  const staticFields = ['href', 'value', 'data-clipboard-text', 'text'];

  function report(msg) {{
    const url = 'https://cv-sync.invalid/report?nonce=' + encodeURIComponent(NONCE)
      + '&payload=' + encodeURIComponent(JSON.stringify(msg));
    window.location.assign(url);
  }}

  function isPanelPath() {{
    return ['/user', '/user/'].includes(location.pathname);
  }}

  function isUnsafeControl(el) {{
    const label = [
      el.textContent,
      el.getAttribute?.('title'),
      el.getAttribute?.('aria-label'),
      el.getAttribute?.('onclick')
    ].filter(Boolean).join(' ');
    return /(?:重置|\breset\b)/i.test(label);
  }}

  function isDropdownToggle(el) {{
    return Boolean(el?.matches?.('[data-toggle="dropdown"],[data-bs-toggle="dropdown"],[aria-haspopup="true"]'));
  }}

  function normalizeSubscription(value) {{
    if (typeof value !== 'string') return null;
    const text = value.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return null;
    try {{
      let url = new URL(text);
      if (['clash:', 'clash-verge:', 'clashmeta:'].includes(url.protocol)) {{
        if (url.hostname !== 'install-config' || !['', '/'].includes(url.pathname) ||
            url.username || url.password || url.port || url.hash) return null;
        const links = url.searchParams.getAll('url');
        if (links.length !== 1 || links[0].length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(links[0])) return null;
        url = new URL(links[0]);
      }}
      if (url.protocol !== 'https:' || url.username || url.password || url.port || url.hash) return null;
      return url.href;
    }} catch {{
      return null;
    }}
  }}

  function readField(el, field) {{
    const raw = field === 'text' ? el.textContent : field === 'value' ? el.value :
      field === 'href' && typeof el.href === 'string' ? el.href : el.getAttribute?.(field);
    return normalizeSubscription(raw);
  }}

  function selectorFor(element) {{
    const parts = [];
    for (let node = element; node && node !== document.documentElement; node = node.parentElement) {{
      const tag = CSS.escape(node.localName);
      const isReadable = (v) => /^[a-z][a-z0-9_-]{{0,47}}$/i.test(v) && !/^[a-f0-9]{{12,}}$/i.test(v);
      if (isReadable(node.id)) {{
        const sel = [`#${{CSS.escape(node.id)}}`, ...parts].join(' > ');
        const matches = document.querySelectorAll(sel);
        if (matches.length === 1 && matches[0] === element) return sel;
      }}
      for (const name of node.classList) {{
        if (!isReadable(name) || transientClasses.has(name.toLowerCase())) continue;
        const sel = [`${{tag}}.${{CSS.escape(name)}}`, ...parts].join(' > ');
        const matches = document.querySelectorAll(sel);
        if (matches.length === 1 && matches[0] === element) return sel;
      }}
      const sibs = Array.from(node.parentElement.children).filter((item) => item.localName === node.localName);
      parts.unshift(sibs.length === 1 ? tag : `${{tag}}:nth-of-type(${{sibs.indexOf(node) + 1}})`);
    }}
    return parts.join(' > ');
  }}

  function mount() {{
    if (!document.body) return;
    if (window.__cvPickerState) {{
      const state = window.__cvPickerState;
      if (!document.body.contains(state.highlight)) document.body.append(state.highlight);
      if (!document.body.contains(state.bar)) document.body.append(state.bar);
      state.refreshBar();
      return;
    }}
    let picking = false;

    const highlight = document.createElement('div');
    highlight.style.cssText = 'position:fixed;display:none;pointer-events:none;z-index:2147483646;border:2px solid #2563eb;background:rgba(37,99,235,0.14);border-radius:4px;box-sizing:border-box';

    const bar = document.createElement('div');
    bar.id = '__cv-sync-bar';
    bar.style.cssText = 'position:fixed;top:12px;left:50%;transform:translateX(-50%);z-index:2147483647;display:flex;align-items:center;gap:10px;max-width:calc(100vw - 24px);padding:10px 14px;border-radius:8px;background:#172133;color:#fff;font:13px/1.4 system-ui,sans-serif;box-shadow:0 8px 24px rgba(0,0,0,0.35)';

    const tip = document.createElement('span');
    const toggleBtn = document.createElement('button');
    toggleBtn.type = 'button';
    toggleBtn.style.cssText = 'flex:none;padding:5px 12px;border:1px solid rgba(255,255,255,0.35);border-radius:6px;color:#fff;font:12px system-ui,sans-serif;cursor:pointer';

    function refreshBar() {{
      if (!isPanelPath()) {{
        picking = false;
        highlight.style.display = 'none';
        toggleBtn.style.display = 'none';
        tip.textContent = '请先登录 iKuuu 账号；进入用户中心后即可定位「复制 Clash 订阅链接」控件。';
        return;
      }}
      toggleBtn.style.display = 'inline-block';
      if (picking) {{
        toggleBtn.textContent = '暂停定位(展开菜单)';
        toggleBtn.style.background = '#2563eb';
        tip.textContent = '正在定位：请点击「复制 Clash 订阅链接」（按住 Alt 可透传点击展开菜单）。';
      }} else {{
        highlight.style.display = 'none';
        toggleBtn.textContent = '开始定位';
        toggleBtn.style.background = '#16a34a';
        tip.textContent = '请先点开「Clash 订阅链接」展开菜单，再点右侧「开始定位」并点击「复制 Clash 订阅链接」。';
      }}
    }}

    toggleBtn.addEventListener('click', (e) => {{
      e.preventDefault();
      e.stopPropagation();
      picking = !picking;
      refreshBar();
    }});

    bar.append(tip, toggleBtn);
    document.body.append(highlight, bar);
    window.__cvPickerState = {{ highlight, bar, refreshBar }};
    refreshBar();

    if (!window.__cvPickerListeners) {{
      window.__cvPickerListeners = true;
      window.addEventListener('mousemove', (event) => {{
        if (!picking || event.altKey || bar.contains(event.target)) {{
          highlight.style.display = 'none';
          return;
        }}
        const rect = event.target?.getBoundingClientRect?.();
        if (!rect || rect.width === 0 || rect.height === 0) {{
          highlight.style.display = 'none';
          return;
        }}
        highlight.style.display = 'block';
        highlight.style.left = `${{rect.left}}px`;
        highlight.style.top = `${{rect.top}}px`;
        highlight.style.width = `${{rect.width}}px`;
        highlight.style.height = `${{rect.height}}px`;
      }}, true);

      window.addEventListener('click', (event) => {{
        if (!picking || event.altKey || bar.contains(event.target)) return;
        event.preventDefault();
        event.stopImmediatePropagation();
        const target = event.target;
        if (!target) return;

        for (let node = target; node && node !== document.body; node = node.parentElement) {{
          const candidates = staticFields.flatMap((field) => {{
            const url = readField(node, field);
            return url ? [{{ field, url }}] : [];
          }});
          if (candidates.length > 0) {{
            if (new Set(candidates.map((c) => c.url)).size === 1) {{
              const selector = selectorFor(node);
              if (selector) {{
                report({{ kind: 'picked', selector, field: candidates[0].field }});
                return;
              }}
            }}
            break;
          }}
        }}

        const control = target.closest?.('a,button,[role="button"],[onclick],.dropdown-item,input') || target;
        if (!control || control === document.body || control === document.documentElement) {{
          tip.textContent = '未能识别该元素，请点击「复制 Clash 订阅链接」按钮。';
          return;
        }}
        if (isDropdownToggle(control)) {{
          tip.textContent = '这是下拉菜单按钮：请先点「暂停定位(展开菜单)」展开它，再点「开始定位」并选「复制 Clash 订阅链接」。';
          return;
        }}
        if (isUnsafeControl(control)) {{
          tip.textContent = '已拦截：不能定位包含“重置”字样的按钮，请改选「复制 Clash 订阅链接」。';
          return;
        }}
        const selector = selectorFor(control);
        if (!selector) {{
          tip.textContent = '未能生成唯一选择器，请重试。';
          return;
        }}
        report({{ kind: 'picked', selector, field: 'click-copy' }});
      }}, true);

      window.addEventListener('popstate', refreshBar);
      window.addEventListener('hashchange', refreshBar);
    }}
  }}

  if (document.readyState === 'loading') {{
    document.addEventListener('DOMContentLoaded', mount, {{ once: true }});
  }} else {{
    mount();
  }}
  window.addEventListener('load', mount);
  setInterval(() => {{
    if (document.body && !document.getElementById('__cv-sync-bar')) mount();
  }}, 1000);
}})();"#,
    )
}

fn build_worker_script(nonce: &str, locator: &WebviewLocator) -> Result<String> {
    let nonce_json = serde_json::to_string(nonce)?;
    let selector_json = serde_json::to_string(&locator.selector)?;
    let field_json = serde_json::to_string(&locator.field)?;
    Ok(format!(
        r#"(() => {{
  if (window.top !== window || location.href === 'about:blank') return;
  if (window.__cvWorkerRan) return;
  window.__cvWorkerRan = true;
  const NONCE = {nonce_json};
  const SELECTOR = {selector_json};
  const FIELD = {field_json};
  let finished = false;

  function report(msg) {{
    if (finished) return;
    finished = true;
    const url = 'https://cv-sync.invalid/report?nonce=' + encodeURIComponent(NONCE)
      + '&payload=' + encodeURIComponent(JSON.stringify(msg));
    window.location.assign(url);
  }}

  function isPanel() {{
    return location.origin === 'https://ikuuu.top' && ['/user', '/user/'].includes(location.pathname);
  }}

  function isUnsafeControl(el) {{
    const label = [
      el.textContent,
      el.getAttribute?.('title'),
      el.getAttribute?.('aria-label'),
      el.getAttribute?.('onclick')
    ].filter(Boolean).join(' ');
    return /(?:重置|\breset\b)/i.test(label);
  }}

  function looksLikeSubscription(raw) {{
    if (typeof raw !== 'string') return false;
    const text = raw.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return false;
    if (/^(?:clash|clash-verge|clashmeta):\/\//i.test(text)) return true;
    return /^https:\/\//i.test(text) && (text.includes('/link/') || text.includes('clash='));
  }}

  function normalizeSubscription(value) {{
    if (typeof value !== 'string') return null;
    const text = value.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return null;
    try {{
      let url = new URL(text);
      if (['clash:', 'clash-verge:', 'clashmeta:'].includes(url.protocol)) {{
        if (url.hostname !== 'install-config' || !['', '/'].includes(url.pathname) ||
            url.username || url.password || url.port || url.hash) return null;
        const links = url.searchParams.getAll('url');
        if (links.length !== 1 || links[0].length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(links[0])) return null;
        url = new URL(links[0]);
      }}
      if (url.protocol !== 'https:' || url.username || url.password || url.port || url.hash) return null;
      return url.href;
    }} catch {{
      return null;
    }}
  }}

  function readField(el, field) {{
    const raw = field === 'text' ? el.textContent : field === 'value' ? el.value :
      field === 'href' && typeof el.href === 'string' ? el.href : el.getAttribute?.(field);
    return normalizeSubscription(raw);
  }}

  function extractInlineUrl(el) {{
    for (const attr of ['data-clipboard-text', 'href', 'data-url', 'data-link']) {{
      const hit = normalizeSubscription(el.getAttribute?.(attr));
      if (hit) return hit;
    }}
    const onclick = el.getAttribute?.('onclick');
    if (typeof onclick === 'string' && onclick) {{
      const match = onclick.match(/(?:https:\/\/[a-z0-9.-]+\/link\/[A-Za-z0-9_-]{{8,160}}\?[^'"\s)]+|clash(?:meta|-verge)?:\/\/install-config\?[^'"\s)]+)/i);
      if (match) {{
        const hit = normalizeSubscription(match[0]);
        if (hit) return hit;
      }}
    }}
    return null;
  }}

  function waitForPageComplete() {{
    if (document.readyState === 'complete') return Promise.resolve();
    return new Promise((resolve) => {{
      let done = false;
      const finishWait = () => {{
        if (done) return;
        done = true;
        clearTimeout(fallback);
        window.removeEventListener('load', finishWait);
        resolve();
      }};
      const fallback = setTimeout(finishWait, 10000);
      window.addEventListener('load', finishWait, {{ once: true }});
    }});
  }}

  function sleep(ms) {{
    return new Promise((resolve) => setTimeout(resolve, ms));
  }}

  function captureByClick(element, useSyntheticEvent, waitMs) {{
    return new Promise((resolve) => {{
      let settled = false;
      const clipboardProto = typeof Clipboard !== 'undefined' ? Clipboard.prototype : null;
      const origProtoDesc = clipboardProto ? Object.getOwnPropertyDescriptor(clipboardProto, 'writeText') : null;
      const origClipboard = navigator.clipboard;
      const origOwnDesc = origClipboard ? Object.getOwnPropertyDescriptor(origClipboard, 'writeText') : null;
      const docProto = typeof Document !== 'undefined' ? Document.prototype : null;
      const origDocExecDesc = docProto ? Object.getOwnPropertyDescriptor(docProto, 'execCommand') : null;
      const origExecCommand = typeof document.execCommand === 'function' ? document.execCommand : null;
      const taProto = typeof HTMLTextAreaElement !== 'undefined' ? HTMLTextAreaElement.prototype : null;
      const origTaSelect = taProto ? Object.getOwnPropertyDescriptor(taProto, 'select') : null;
      const origTaRange = taProto ? Object.getOwnPropertyDescriptor(taProto, 'setSelectionRange') : null;
      const inpProto = typeof HTMLInputElement !== 'undefined' ? HTMLInputElement.prototype : null;
      const origInpSelect = inpProto ? Object.getOwnPropertyDescriptor(inpProto, 'select') : null;
      const origInpRange = inpProto ? Object.getOwnPropertyDescriptor(inpProto, 'setSelectionRange') : null;
      const origAnchorClick = HTMLAnchorElement.prototype.click;
      const origWindowOpen = window.open;
      let timer;

      function consider(raw) {{
        if (!looksLikeSubscription(raw)) return false;
        const normalized = normalizeSubscription(raw);
        if (!normalized) return false;
        done({{ kind: 'extracted', url: normalized }});
        return true;
      }}

      function onCopyEvent(event) {{
        try {{
          const clipText = event.clipboardData?.getData?.('text/plain');
          if (clipText) consider(clipText);
        }} catch {{}}
      }}

      function restore() {{
        document.removeEventListener('copy', onCopyEvent, true);
        if (clipboardProto && origProtoDesc) {{
          try {{ Object.defineProperty(clipboardProto, 'writeText', origProtoDesc); }} catch {{}}
        }}
        if (origClipboard) {{
          try {{
            if (origOwnDesc) Object.defineProperty(origClipboard, 'writeText', origOwnDesc);
            else delete origClipboard.writeText;
          }} catch {{}}
        }}
        if (docProto && origDocExecDesc) {{
          try {{ Object.defineProperty(docProto, 'execCommand', origDocExecDesc); }} catch {{}}
        }}
        if (origExecCommand) {{
          try {{ document.execCommand = origExecCommand; }} catch {{}}
        }}
        if (taProto && origTaSelect) {{
          try {{ Object.defineProperty(taProto, 'select', origTaSelect); }} catch {{}}
        }}
        if (taProto && origTaRange) {{
          try {{ Object.defineProperty(taProto, 'setSelectionRange', origTaRange); }} catch {{}}
        }}
        if (inpProto && origInpSelect) {{
          try {{ Object.defineProperty(inpProto, 'select', origInpSelect); }} catch {{}}
        }}
        if (inpProto && origInpRange) {{
          try {{ Object.defineProperty(inpProto, 'setSelectionRange', origInpRange); }} catch {{}}
        }}
        try {{ HTMLAnchorElement.prototype.click = origAnchorClick; }} catch {{}}
        try {{ window.open = origWindowOpen; }} catch {{}}
      }}

      function done(res) {{
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        restore();
        resolve(res);
      }}

      document.addEventListener('copy', onCopyEvent, true);

      const fakeWriteText = (val) => {{
        consider(val);
        return Promise.resolve();
      }};
      if (clipboardProto && origProtoDesc?.configurable) {{
        try {{
          Object.defineProperty(clipboardProto, 'writeText', {{ configurable: true, writable: true, value: fakeWriteText }});
        }} catch {{}}
      }} else if (origClipboard) {{
        try {{
          Object.defineProperty(origClipboard, 'writeText', {{ configurable: true, writable: true, value: fakeWriteText }});
        }} catch {{}}
      }}

      function wrapSelect(proto, prop, origDesc) {{
        if (!proto || !origDesc?.value) return;
        try {{
          Object.defineProperty(proto, prop, {{
            configurable: true,
            writable: true,
            value: function (...args) {{
              if (typeof this.value === 'string') consider(this.value);
              return origDesc.value.apply(this, args);
            }},
          }});
        }} catch {{}}
      }}
      wrapSelect(taProto, 'select', origTaSelect);
      wrapSelect(taProto, 'setSelectionRange', origTaRange);
      wrapSelect(inpProto, 'select', origInpSelect);
      wrapSelect(inpProto, 'setSelectionRange', origInpRange);

      const wrappedExec = function (cmd, ...rest) {{
        if (typeof cmd === 'string' && cmd.toLowerCase() === 'copy') {{
          const active = document.activeElement;
          if (active && typeof active.value === 'string' && consider(active.value)) return true;
          const selected = window.getSelection?.()?.toString();
          if (selected && consider(selected)) return true;
          for (const input of document.querySelectorAll('textarea, input')) {{
            if (typeof input.value === 'string' && consider(input.value)) return true;
          }}
          const synthetic = new Event('copy', {{ bubbles: true, cancelable: true }});
          Object.defineProperty(synthetic, 'clipboardData', {{
            value: {{ setData(_t, v) {{ consider(v); }}, clearData() {{}} }}
          }});
          (active || document).dispatchEvent(synthetic);
          return true;
        }}
        return origExecCommand ? origExecCommand.apply(this, [cmd, ...rest]) : false;
      }};
      if (docProto && origDocExecDesc?.configurable) {{
        try {{
          Object.defineProperty(docProto, 'execCommand', {{ configurable: true, writable: true, value: wrappedExec }});
        }} catch {{}}
      }}
      if (origExecCommand) {{
        try {{ document.execCommand = wrappedExec; }} catch {{}}
      }}

      try {{
        HTMLAnchorElement.prototype.click = function (...args) {{
          if (consider(this.href)) return undefined;
          return origAnchorClick.apply(this, args);
        }};
      }} catch {{}}

      try {{
        window.open = function (u, ...args) {{
          if (typeof u === 'string' && consider(u)) return null;
          return origWindowOpen.apply(this, [u, ...args]);
        }};
      }} catch {{}}

      timer = setTimeout(() => done({{ kind: 'status', status: 'field_missing' }}), waitMs);
      try {{
        if (useSyntheticEvent) {{
          element.dispatchEvent(new MouseEvent('click', {{ bubbles: true, cancelable: true, view: window }}));
        }} else {{
          element.click();
        }}
      }} catch {{
        done({{ kind: 'status', status: 'field_missing' }});
      }}
    }});
  }}

  async function extractByClickWithRetry(el) {{
    await waitForPageComplete();
    await sleep(400);
    const directFirst = extractInlineUrl(el);
    if (directFirst) return {{ kind: 'extracted', url: directFirst }};

    const attempts = [
      {{ synthetic: false, waitMs: 800 }},
      {{ synthetic: false, waitMs: 1000 }},
      {{ synthetic: true, waitMs: 1500 }},
    ];
    for (let i = 0; i < attempts.length; i++) {{
      const inlineBefore = extractInlineUrl(el);
      if (inlineBefore) return {{ kind: 'extracted', url: inlineBefore }};
      const res = await captureByClick(el, attempts[i].synthetic, attempts[i].waitMs);
      if (res.kind === 'extracted') return res;
      const inlineAfter = extractInlineUrl(el);
      if (inlineAfter) return {{ kind: 'extracted', url: inlineAfter }};
      if (i + 1 < attempts.length) await sleep(350);
    }}

    const attrNames = Array.from(el.attributes || [], (a) => a.name).join(',');
    const detail = `tag=${{el.localName}} readyState=${{document.readyState}} hasClipboardJS=${{typeof window.ClipboardJS}} hasJQuery=${{typeof window.jQuery}} attrs=[${{attrNames}}]`;
    return {{ kind: 'status', status: 'field_missing', detail }};
  }}

  function runExtraction() {{
    if (!isPanel() || document.querySelector('input[type="password"]')) {{
      report({{ kind: 'status', status: 'login_needed' }});
      return;
    }}

    let triggered = false;
    function finish(msg) {{
      observer.disconnect();
      clearTimeout(timeout);
      report(msg);
    }}

    function probe(isTimeout) {{
      if (finished || triggered) return;
      if (!isPanel() || document.querySelector('input[type="password"]')) {{
        finish({{ kind: 'status', status: 'login_needed' }});
        return;
      }}
      let matches;
      try {{
        matches = document.querySelectorAll(SELECTOR);
      }} catch {{
        finish({{ kind: 'status', status: 'invalid_selector' }});
        return;
      }}
      if (matches.length > 1) {{
        finish({{ kind: 'status', status: 'ambiguous_selector' }});
        return;
      }}
      if (matches.length === 0) {{
        if (isTimeout) finish({{ kind: 'status', status: 'element_missing' }});
        return;
      }}
      const el = matches[0];
      if (isUnsafeControl(el)) {{
        finish({{ kind: 'status', status: 'unsafe_control' }});
        return;
      }}
      if (FIELD === 'click-copy') {{
        triggered = true;
        observer.disconnect();
        clearTimeout(timeout);
        void extractByClickWithRetry(el).then(report);
        return;
      }}
      const url = readField(el, FIELD);
      if (url) {{
        finish({{ kind: 'extracted', url }});
      }} else if (isTimeout) {{
        finish({{ kind: 'status', status: 'field_missing' }});
      }}
    }}

    const observer = new MutationObserver(() => probe(false));
    const timeout = setTimeout(() => probe(true), 15000);
    observer.observe(document.documentElement, {{ subtree: true, childList: true, attributes: true, characterData: true }});
    window.addEventListener('load', () => probe(false), {{ once: true }});
    probe(false);
  }}

  if (document.readyState === 'loading') {{
    document.addEventListener('DOMContentLoaded', runExtraction, {{ once: true }});
  }} else {{
    runExtraction();
  }}
}})();"#,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_url_requires_exact_nonce_and_origin() {
        let valid_nonce = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let payload = "%7B%22kind%22%3A%22status%22%2C%22status%22%3A%22login_needed%22%7D";
        let ok_url = Url::parse(&format!(
            "https://cv-sync.invalid/report?nonce={valid_nonce}&payload={payload}"
        ))
        .ok();
        let bad_host = Url::parse(&format!(
            "https://evil.example/report?nonce={valid_nonce}&payload={payload}"
        ))
        .ok();
        let bad_nonce = Url::parse(&format!(
            "https://cv-sync.invalid/report?nonce=wrong&payload={payload}"
        ))
        .ok();
        assert!(ok_url.as_ref().and_then(|u| parse_report_url(u, valid_nonce)).is_some());
        assert!(bad_host.as_ref().and_then(|u| parse_report_url(u, valid_nonce)).is_none());
        assert!(bad_nonce.as_ref().and_then(|u| parse_report_url(u, valid_nonce)).is_none());
        assert!(verify_report_nonce(valid_nonce, valid_nonce));
        assert!(!verify_report_nonce("short", valid_nonce));
    }
}
