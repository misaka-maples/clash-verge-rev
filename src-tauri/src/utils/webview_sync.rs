use super::{
    browser_sync::{
        self, BrowserSubscriptionStatus, LOGIN_WINDOW_LABEL, WORKER_WINDOW_LABEL, WebviewLocator, WebviewProxyMode,
        keys_match, normalize_subscription_url,
    },
    server,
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
        page_url: String,
        #[serde(default)]
        trigger_selector: Option<String>,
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

fn webview_data_dir(uid: &str) -> Result<PathBuf> {
    let dir = browser_sync::webview_profile_dir(uid)?;
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

async fn resolve_webview_proxy_uri(mode: WebviewProxyMode) -> Option<String> {
    match mode {
        WebviewProxyMode::Direct => None,
        WebviewProxyMode::Clash => {
            let port = crate::config::MixedPort::desired().await;
            Some(format!("http://127.0.0.1:{port}"))
        }
    }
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
        matches!(url.scheme(), "https" | "about" | "blob" | "data")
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
fn configure_webview_and_load(win: &tauri::WebviewWindow, target_url: &str, proxy_uri: Option<String>) {
    use webkit2gtk::{
        CookieAcceptPolicy, CookieManagerExt as _, NetworkProxyMode, NetworkProxySettings, WebViewExt as _,
        WebsiteDataManagerExt as _,
    };
    let target = target_url.to_string();
    let _ = win.with_webview(move |platform_webview| {
        let webview = platform_webview.inner();
        if let Some(dm) = webview.website_data_manager() {
            dm.set_itp_enabled(false);
            if let Some(cm) = dm.cookie_manager() {
                cm.set_accept_policy(CookieAcceptPolicy::Always);
            }
            if let Some(ref uri) = proxy_uri {
                let mut settings = NetworkProxySettings::new(
                    Some(uri.as_str()),
                    &["localhost", "127.0.0.1", "cv-sync.invalid"],
                );
                dm.set_network_proxy_settings(NetworkProxyMode::Custom, Some(&mut settings));
            } else {
                dm.set_network_proxy_settings(NetworkProxyMode::NoProxy, None);
            }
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
fn configure_webview_and_load(win: &tauri::WebviewWindow, target_url: &str, _proxy_uri: Option<String>) {
    if let Ok(url) = Url::parse(target_url) {
        let _ = win.navigate(url);
    }
}

pub(crate) async fn open_setup_window(uid: String, panel_url: String, proxy_mode: WebviewProxyMode) -> Result<()> {
    let (normalized_panel, proxy_mode) = browser_sync::prepare_webview_setup(&uid, &panel_url, proxy_mode).await?;
    let app_handle = crate::core::handle::Handle::app_handle();

    let _guard = WEBVIEW_RUN_LOCK.lock().await;
    destroy_window_and_wait(LOGIN_WINDOW_LABEL).await;
    destroy_window_and_wait(WORKER_WINDOW_LABEL).await;
    let nonce = server::random_token()?;
    let data_dir = webview_data_dir(&uid)?;
    let proxy_uri = resolve_webview_proxy_uri(proxy_mode).await;
    let blank_url = Url::parse("about:blank")?;
    let script = build_picker_script(&nonce);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let nav_filter = build_navigation_filter(nonce, tx.clone(), false);

    #[cfg_attr(target_os = "linux", allow(unused_mut))]
    let mut builder = WebviewWindowBuilder::new(app_handle, LOGIN_WINDOW_LABEL, WebviewUrl::External(blank_url))
        .title("订阅面板登录与链接定位 - Clash Verge")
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
        });

    #[cfg(not(target_os = "linux"))]
    if let Some(proxy_url) = proxy_uri.as_deref().and_then(|u| Url::parse(u).ok()) {
        builder = builder.proxy_url(proxy_url);
    }

    let win = builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to open login window: {e}"))?;

    configure_webview_and_load(&win, &normalized_panel, proxy_uri);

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
                WebviewMessage::Picked {
                    selector,
                    field,
                    page_url,
                    trigger_selector,
                } => {
                    let locator = WebviewLocator {
                        selector,
                        field,
                        trigger_selector,
                    };
                    if let Err(err) = browser_sync::save_webview_locator(&uid, locator, &page_url).await {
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
    let (locator, target_url, proxy_mode) = browser_sync::get_webview_check_target(&uid).await?;
    let nonce = server::random_token()?;
    let data_dir = webview_data_dir(&uid)?;
    let proxy_uri = resolve_webview_proxy_uri(proxy_mode).await;
    let blank_url = Url::parse("about:blank")?;
    let script = build_worker_script(&nonce, &locator, &target_url)?;

    destroy_window_and_wait(WORKER_WINDOW_LABEL).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let nav_filter = build_navigation_filter(nonce, tx.clone(), true);

    #[cfg_attr(target_os = "linux", allow(unused_mut))]
    let mut builder = WebviewWindowBuilder::new(app_handle, WORKER_WINDOW_LABEL, WebviewUrl::External(blank_url))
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
        });

    #[cfg(not(target_os = "linux"))]
    if let Some(proxy_url) = proxy_uri.as_deref().and_then(|u| Url::parse(u).ok()) {
        builder = builder.proxy_url(proxy_url);
    }

    let win = builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to start sync worker window: {e}"))?;

    configure_webview_and_load(&win, &target_url, proxy_uri);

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
  if (window.top !== window || location.protocol !== 'https:') return;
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

  function hasPasswordInput() {{
    return Array.from(document.querySelectorAll('input[type="password"]'))
      .some((el) => el.offsetParent !== null);
  }}

  function isChallengePage() {{
    return Boolean(
      document.querySelector('#challenge-running, #challenge-stage, #cf-challenge-running, iframe[src*="challenges.cloudflare.com"]')
    ) || /^\/cdn-cgi\/challenge-platform\//i.test(location.pathname);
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

  function normalizeSubscription(value, ignoreSamePage = true) {{
    if (typeof value !== 'string') return null;
    const text = value.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return null;
    if (/^(?:#|javascript:)/i.test(text)) return null;
    try {{
      let url = new URL(text);
      if (['clash:', 'clash-verge:', 'clashmeta:'].includes(url.protocol)) {{
        if (url.hostname !== 'install-config' || !['', '/'].includes(url.pathname) ||
            url.username || url.password || url.port || url.hash) return null;
        const links = url.searchParams.getAll('url');
        if (links.length !== 1 || links[0].length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(links[0])) return null;
        url = new URL(links[0]);
      }}
      if (url.protocol !== 'https:' || url.username || url.password || url.hash) return null;
      const host = url.hostname.toLowerCase();
      if (!host.includes('.') || host === 'localhost' || host.endsWith('.localhost') ||
          host.endsWith('.local') || host.endsWith('.invalid') || host.endsWith('.internal')) return null;
      if (url.pathname === '/' && url.search === '') return null;
      if (ignoreSamePage && (url.origin + url.pathname + url.search) === (location.origin + location.pathname + location.search)) return null;
      return url.href;
    }} catch {{
      return null;
    }}
  }}

  function readField(el, field) {{
    if (field === 'href') {{
      const attr = el.getAttribute?.('href');
      if (!attr || attr.trim() === '#' || /^\s*javascript:/i.test(attr)) return null;
    }}
    const raw = field === 'text' ? el.textContent : field === 'value' ? el.value :
      field === 'href' && typeof el.href === 'string' ? el.href : el.getAttribute?.(field);
    return normalizeSubscription(raw, field === 'href');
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
    if (isChallengePage()) {{
      if (window.__cvPickerState) {{
        window.__cvPickerState.highlight.remove();
        window.__cvPickerState.bar.remove();
      }}
      return;
    }}
    if (window.__cvPickerState) {{
      const state = window.__cvPickerState;
      if (!document.body.contains(state.highlight)) document.body.append(state.highlight);
      if (!document.body.contains(state.bar)) document.body.append(state.bar);
      state.refreshBar();
      return;
    }}
    let picking = false;
    let lastTriggerSelector = null;
    let lastTriggerHref = '';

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
      toggleBtn.style.display = 'inline-block';
      if (picking) {{
        toggleBtn.textContent = '暂停定位(展开菜单)';
        toggleBtn.style.background = '#2563eb';
        tip.textContent = '正在定位：请点击「复制订阅链接」控件（按住 Alt 可透传点击展开菜单）。';
      }} else if (hasPasswordInput()) {{
        highlight.style.display = 'none';
        toggleBtn.textContent = '开始定位';
        toggleBtn.style.background = '#16a34a';
        tip.textContent = '请先完成登录并进入订阅页面；如需展开下拉菜单请先点开，再点右侧「开始定位」。';
      }} else {{
        highlight.style.display = 'none';
        toggleBtn.textContent = '开始定位';
        toggleBtn.style.background = '#16a34a';
        tip.textContent = '请先进入订阅页面并展开所需菜单，再点右侧「开始定位」并点击「复制 Clash 订阅链接」。';
      }}
    }}

    function reportPicked(selector, field) {{
      const trigger_selector = (lastTriggerHref === location.href && lastTriggerSelector && lastTriggerSelector !== selector)
        ? lastTriggerSelector
        : null;
      report({{ kind: 'picked', selector, field, page_url: location.href, trigger_selector }});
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
        if (bar.contains(event.target)) return;
        if (!picking || event.altKey) {{
          const trigger = event.target?.closest?.('button,a,[role="button"],.dropdown-toggle,.ant-dropdown-trigger,.el-dropdown,.n-dropdown,[aria-haspopup="true"]');
          if (trigger && !isUnsafeControl(trigger)) {{
            const sel = selectorFor(trigger);
            if (sel) {{
              lastTriggerSelector = sel;
              lastTriggerHref = location.href;
            }}
          }}
          return;
        }}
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
                reportPicked(selector, candidates[0].field);
                return;
              }}
            }}
            break;
          }}
        }}

        const control = target.closest?.('a,button,[role="button"],[onclick],.dropdown-item,input') || target;
        if (!control || control === document.body || control === document.documentElement) {{
          tip.textContent = '未能识别该元素，请点击「复制订阅链接」按钮。';
          return;
        }}
        if (isDropdownToggle(control)) {{
          tip.textContent = '这是下拉菜单按钮：请先点「暂停定位(展开菜单)」展开它，再点「开始定位」并选「复制订阅链接」。';
          return;
        }}
        if (isUnsafeControl(control)) {{
          tip.textContent = '已拦截：不能定位包含“重置”字样的按钮，请改选「复制订阅链接」。';
          return;
        }}
        const selector = selectorFor(control);
        if (!selector) {{
          tip.textContent = '未能生成唯一选择器，请重试。';
          return;
        }}
        reportPicked(selector, 'click-copy');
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

fn build_worker_script(nonce: &str, locator: &WebviewLocator, target_url: &str) -> Result<String> {
    let nonce_json = serde_json::to_string(nonce)?;
    let selector_json = serde_json::to_string(&locator.selector)?;
    let field_json = serde_json::to_string(&locator.field)?;
    let target_url_json = serde_json::to_string(target_url)?;
    let trigger_selector_json = serde_json::to_string(&locator.trigger_selector)?;
    Ok(format!(
        r#"(() => {{
  if (window.top !== window || location.href === 'about:blank') return;
  if (window.__cvWorkerRan) return;
  window.__cvWorkerRan = true;
  const NONCE = {nonce_json};
  const SELECTOR = {selector_json};
  const FIELD = {field_json};
  const TARGET_URL = {target_url_json};
  const TRIGGER_SELECTOR = {trigger_selector_json};
  let finished = false;

  function report(msg) {{
    if (finished) return;
    finished = true;
    const url = 'https://cv-sync.invalid/report?nonce=' + encodeURIComponent(NONCE)
      + '&payload=' + encodeURIComponent(JSON.stringify(msg));
    window.location.assign(url);
  }}

  function isChallengePage() {{
    return Boolean(
      document.querySelector('#challenge-running, #challenge-stage, #cf-challenge-running, iframe[src*="challenges.cloudflare.com"]')
    ) || /^\/cdn-cgi\/challenge-platform\//i.test(location.pathname);
  }}

  function isLikelyLoginPage() {{
    if (isChallengePage()) return true;
    const hasVisiblePw = Array.from(document.querySelectorAll('input[type="password"]'))
      .some((el) => el.offsetParent !== null);
    if (hasVisiblePw) return true;
    try {{
      const targetParsed = new URL(TARGET_URL);
      const loginRe = /(?:^|\/|#\/)(?:login|signin|sign-in|auth\/login|passport)(?:\/|\?|$)/i;
      const currentRoute = location.pathname + location.hash;
      const targetRoute = targetParsed.pathname + targetParsed.hash;
      return loginRe.test(currentRoute) && !loginRe.test(targetRoute);
    }} catch {{
      return false;
    }}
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

  function normalizeSubscription(value, ignoreSamePage = true) {{
    if (typeof value !== 'string') return null;
    const text = value.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return null;
    if (/^(?:#|javascript:)/i.test(text)) return null;
    try {{
      let url = new URL(text);
      if (['clash:', 'clash-verge:', 'clashmeta:'].includes(url.protocol)) {{
        if (url.hostname !== 'install-config' || !['', '/'].includes(url.pathname) ||
            url.username || url.password || url.port || url.hash) return null;
        const links = url.searchParams.getAll('url');
        if (links.length !== 1 || links[0].length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(links[0])) return null;
        url = new URL(links[0]);
      }}
      if (url.protocol !== 'https:' || url.username || url.password || url.hash) return null;
      const host = url.hostname.toLowerCase();
      if (!host.includes('.') || host === 'localhost' || host.endsWith('.localhost') ||
          host.endsWith('.local') || host.endsWith('.invalid') || host.endsWith('.internal')) return null;
      if (url.pathname === '/' && url.search === '') return null;
      if (ignoreSamePage && (url.origin + url.pathname + url.search) === (location.origin + location.pathname + location.search)) return null;
      return url.href;
    }} catch {{
      return null;
    }}
  }}

  function looksLikeSubscription(raw) {{
    if (typeof raw !== 'string') return false;
    const text = raw.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return false;
    if (/^(?:clash|clash-verge|clashmeta):\/\/install-config/i.test(text)) return true;
    const normalized = normalizeSubscription(text, true);
    if (!normalized) return false;
    try {{
      const u = new URL(normalized);
      if (u.href === TARGET_URL) return false;
      return !/\.(?:js|css|png|jpe?g|gif|svg|ico|woff2?|ttf|map)$/i.test(u.pathname);
    }} catch {{
      return false;
    }}
  }}

  function readField(el, field) {{
    if (field === 'href') {{
      const attr = el.getAttribute?.('href');
      if (!attr || attr.trim() === '#' || /^\s*javascript:/i.test(attr)) return null;
    }}
    const raw = field === 'text' ? el.textContent : field === 'value' ? el.value :
      field === 'href' && typeof el.href === 'string' ? el.href : el.getAttribute?.(field);
    return normalizeSubscription(raw, field === 'href');
  }}

  function extractInlineUrl(el) {{
    for (const attr of ['data-clipboard-text', 'data-url', 'data-link', 'data-sub', 'href']) {{
      const raw = el.getAttribute?.(attr);
      if (attr === 'href' && (!raw || raw.trim() === '#' || /^\s*javascript:/i.test(raw))) continue;
      const hit = normalizeSubscription(raw, attr === 'href');
      if (hit && looksLikeSubscription(hit)) return hit;
    }}
    const onclick = el.getAttribute?.('onclick');
    if (typeof onclick === 'string' && onclick) {{
      const matches = onclick.match(/(?:clash(?:meta|-verge)?:\/\/install-config\?[^'"\s)]+|https:\/\/[^'"\s)]+)/ig) || [];
      for (const candidate of matches) {{
        const hit = normalizeSubscription(candidate, false);
        if (hit && looksLikeSubscription(hit)) return hit;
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
    let triggered = false;
    let triggerClicked = false;
    let pageSettled = false;
    const startedAt = Date.now();
    let settledTimer = null;
    let triggerTimer = null;

    function finish(msg) {{
      observer.disconnect();
      clearTimeout(timeout);
      if (settledTimer) clearTimeout(settledTimer);
      if (triggerTimer) clearTimeout(triggerTimer);
      report(msg);
    }}

    function probe(isTimeout) {{
      if (finished || triggered) return;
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
        if (TRIGGER_SELECTOR && !triggerClicked && (Date.now() - startedAt >= 3000 || isTimeout)) {{
          try {{
            const tMatches = document.querySelectorAll(TRIGGER_SELECTOR);
            if (tMatches.length === 1 && !isUnsafeControl(tMatches[0])) {{
              triggerClicked = true;
              tMatches[0].click();
              return;
            }}
          }} catch {{}}
        }}
        if (isTimeout) {{
          finish({{ kind: 'status', status: isLikelyLoginPage() ? 'login_needed' : 'element_missing' }});
          return;
        }}
        if (pageSettled && isLikelyLoginPage()) {{
          finish({{ kind: 'status', status: 'login_needed' }});
        }}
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
        if (settledTimer) clearTimeout(settledTimer);
        if (triggerTimer) clearTimeout(triggerTimer);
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
    if (TRIGGER_SELECTOR) {{
      triggerTimer = setTimeout(() => probe(false), 3100);
    }}
    const markSettled = () => {{
      settledTimer = setTimeout(() => {{
        pageSettled = true;
        probe(false);
      }}, 1200);
    }};
    if (document.readyState === 'complete') {{
      markSettled();
    }} else {{
      window.addEventListener('load', () => {{
        probe(false);
        markSettled();
      }}, {{ once: true }});
    }}
    observer.observe(document.documentElement, {{ subtree: true, childList: true, attributes: true, characterData: true }});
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
