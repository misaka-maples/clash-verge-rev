use super::{dirs, server, webview_sync};
use crate::{
    config::{Config, PrfOption},
    feat,
};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{io::ErrorKind, path::Path, path::PathBuf};
use tauri::Url;

pub(crate) const LOGIN_WINDOW_LABEL: &str = "browser-sync-login";
pub(crate) const WORKER_WINDOW_LABEL: &str = "browser-sync-worker";
pub(crate) const DEFAULT_INTERVAL_MINUTES: u64 = 30;
const MIN_INTERVAL_MINUTES: u64 = 5;
const MAX_INTERVAL_MINUTES: u64 = 1440;

const ENDPOINT: &str = "/commands/browser-sync";
const BINDINGS_FILE: &str = "browser-subscriptions.json";
const WEBVIEW_PROFILE_DIR: &str = "webview-sync-profile";
static BINDING_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum WebviewProxyMode {
    #[default]
    Direct,
    Clash,
}

#[derive(Serialize, specta::Type)]
pub struct BrowserSubscriptionPair {
    pub endpoint: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, specta::Type)]
pub struct WebviewLocator {
    pub selector: String,
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_selector: Option<String>,
}

fn validate_selector(selector: &str) -> Result<()> {
    ensure!(
        !selector.is_empty()
            && selector.len() <= 512
            && !selector.bytes().any(|b| b < 0x20 || b == 0x7f)
            && !selector.contains("://")
            && !has_attr_value_matcher(selector),
        "invalid webview locator selector"
    );
    Ok(())
}

impl WebviewLocator {
    pub(crate) fn validate(&self) -> Result<()> {
        validate_selector(&self.selector)?;
        if let Some(trigger) = self.trigger_selector.as_deref() {
            validate_selector(trigger)?;
        }
        ensure!(
            matches!(
                self.field.as_str(),
                "href" | "value" | "data-clipboard-text" | "text" | "click-copy"
            ),
            "invalid webview locator field"
        );
        Ok(())
    }
}

fn has_attr_value_matcher(selector: &str) -> bool {
    const ATTRS: [&str; 5] = ["href", "value", "data-clipboard-text", "data-url", "data-link"];
    let bytes = selector.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'[' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            let rest = &selector[idx..];
            let rest_lower = rest.to_ascii_lowercase();
            for attr in ATTRS {
                if let Some(after) = rest_lower.strip_prefix(attr) {
                    let trimmed = after.trim_start();
                    if trimmed.starts_with('=')
                        || ["~=", "|=", "^=", "$=", "*="]
                            .iter()
                            .any(|op| trimmed.starts_with(op))
                    {
                        return true;
                    }
                }
            }
        } else {
            idx += 1;
        }
    }
    false
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct WebviewSyncConfig {
    pub enabled: bool,
    pub panel_url: String,
    #[serde(default)]
    pub target_url: String,
    #[serde(default)]
    pub proxy_mode: WebviewProxyMode,
    pub locator: Option<WebviewLocator>,
    pub interval_minutes: u64,
    pub last_status: Option<String>,
    pub last_checked_at: Option<i64>,
}

impl WebviewSyncConfig {
    const fn new_default(panel_url: String) -> Self {
        Self {
            enabled: false,
            panel_url,
            target_url: String::new(),
            proxy_mode: WebviewProxyMode::Direct,
            locator: None,
            interval_minutes: DEFAULT_INTERVAL_MINUTES,
            last_status: None,
            last_checked_at: None,
        }
    }

    const fn effective_target_url(&self) -> Option<&str> {
        if !self.target_url.is_empty() {
            Some(self.target_url.as_str())
        } else if !self.panel_url.is_empty() {
            Some(self.panel_url.as_str())
        } else {
            None
        }
    }

    const fn clamped_interval(&self) -> u64 {
        let val = if self.interval_minutes == 0 {
            DEFAULT_INTERVAL_MINUTES
        } else {
            self.interval_minutes
        };
        if val < MIN_INTERVAL_MINUTES {
            MIN_INTERVAL_MINUTES
        } else if val > MAX_INTERVAL_MINUTES {
            MAX_INTERVAL_MINUTES
        } else {
            val
        }
    }
}

#[derive(Clone, Debug, Serialize, specta::Type)]
pub struct BrowserSubscriptionStatus {
    pub paired: bool,
    pub verified: bool,
    pub webview_enabled: bool,
    pub panel_url: String,
    pub target_url: String,
    pub proxy_mode: WebviewProxyMode,
    pub locator: Option<WebviewLocator>,
    pub interval_minutes: u64,
    pub last_status: Option<String>,
    pub last_checked_at: Option<i64>,
    pub checking: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BrowserSubscriptionRequest {
    pub url: String,
}

#[derive(Serialize)]
pub(super) struct BrowserSubscriptionResponse {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

impl BrowserSubscriptionResponse {
    pub(super) const fn status(status: &'static str) -> Self {
        Self { status, code: None }
    }

    pub(super) const fn error(code: &'static str) -> Self {
        Self {
            status: "error",
            code: Some(code),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct SubscriptionSource {
    host: String,
    #[serde(default)]
    path: String,
    query: Vec<(String, String)>,
}

struct SubscriptionLink {
    url: Url,
    source: SubscriptionSource,
    base_domain: String,
}

pub(crate) fn is_allowed_public_domain(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    !lower.is_empty()
        && lower.contains('.')
        && lower != "localhost"
        && !lower.ends_with(".localhost")
        && !lower.ends_with(".local")
        && !lower.ends_with(".invalid")
        && !lower.ends_with(".internal")
}

pub(crate) fn validate_panel_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "panel url is empty");
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    ensure!(
        candidate.len() <= 2048
            && candidate
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'\\'),
        "invalid panel url"
    );
    let url = Url::parse(&candidate)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.domain().is_some_and(is_allowed_public_domain),
        "unsupported panel url"
    );
    Ok(url.to_string())
}

fn base_domain(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('.').collect();
    if parts.len() >= 3
        && parts[parts.len() - 1].len() == 2
        && matches!(
            parts[parts.len() - 2],
            "co" | "com" | "net" | "org" | "gov" | "edu"
        )
    {
        return parts[parts.len() - 3..].join(".");
    }
    if parts.len() >= 2 {
        return parts[parts.len() - 2..].join(".");
    }
    lower
}

pub(crate) fn normalize_subscription_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 2048
            && trimmed
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'\\'),
        "invalid subscription address"
    );
    let parsed = Url::parse(trimmed)?;
    if matches!(parsed.scheme(), "clash" | "clash-verge" | "clashmeta") {
        ensure!(
            parsed.host_str() == Some("install-config")
                && matches!(parsed.path(), "" | "/")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.fragment().is_none(),
            "unsupported clash scheme address"
        );
        let urls: Vec<_> = parsed
            .query_pairs()
            .filter_map(|(k, v)| (k == "url").then(|| v.into_owned()))
            .collect();
        ensure!(urls.len() == 1, "missing single url parameter in clash scheme");
        let inner = urls[0].trim();
        ensure!(
            !inner.is_empty()
                && inner.len() <= 2048
                && inner.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'\\'),
            "invalid embedded subscription address"
        );
        return Ok(inner.to_string());
    }
    Ok(trimmed.to_string())
}

impl SubscriptionLink {
    fn parse(raw: &str) -> Result<Self> {
        let normalized = normalize_subscription_url(raw)?;
        let mut url = Url::parse(&normalized)?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none(),
            "unsupported subscription origin"
        );
        let host = url.domain().context("subscription address has no DNS name")?.to_owned();
        ensure!(is_allowed_public_domain(&host), "unsupported subscription host");
        let path = url.path().to_string();
        ensure!(path != "/" || url.query().is_some(), "unsupported subscription path");
        let mut query: Vec<_> = url.query_pairs().into_owned().collect();
        query.sort_unstable();
        if !query.is_empty() {
            url.query_pairs_mut().clear().extend_pairs(&query);
        }
        let base_domain = base_domain(&host);
        Ok(Self {
            url,
            source: SubscriptionSource { host, path, query },
            base_domain,
        })
    }

    fn digest(&self) -> [u8; 32] {
        digest(self.url.as_str())
    }
}

#[derive(Deserialize, Serialize)]
struct SubscriptionBinding {
    uid: String,
    pairing_key: [u8; 32],
    initial_url: [u8; 32],
    source: SubscriptionSource,
    verified: bool,
    #[serde(default)]
    pending_reload: bool,
    #[serde(default)]
    webview: Option<WebviewSyncConfig>,
}

impl SubscriptionBinding {
    fn to_status(&self, fallback_panel_url: &str) -> BrowserSubscriptionStatus {
        let wv = self.webview.as_ref();
        BrowserSubscriptionStatus {
            paired: true,
            verified: self.verified,
            webview_enabled: wv.is_some_and(|w| w.enabled),
            panel_url: wv
                .map(|w| w.panel_url.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_panel_url)
                .to_string(),
            target_url: wv.map(|w| w.target_url.clone()).unwrap_or_default(),
            proxy_mode: wv.map_or(WebviewProxyMode::Direct, |w| w.proxy_mode),
            locator: wv.and_then(|w| w.locator.clone()),
            interval_minutes: wv.map_or(DEFAULT_INTERVAL_MINUTES, WebviewSyncConfig::clamped_interval),
            last_status: wv.and_then(|w| w.last_status.clone()),
            last_checked_at: wv.and_then(|w| w.last_checked_at),
            checking: webview_sync::is_checking(),
        }
    }
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

pub(crate) fn keys_match(provided: &[u8; 32], expected: &[u8; 32]) -> bool {
    provided
        .iter()
        .zip(expected)
        .fold(0, |diff, (left, right)| diff | (left ^ right))
        == 0
}

fn bindings() -> Result<(PathBuf, Vec<SubscriptionBinding>)> {
    let path = dirs::preinit_app_data_dir()?.join(BINDINGS_FILE);
    let value = match std::fs::symlink_metadata(&path) {
        Ok(_) => server::read_private_record(&path)?,
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Ok((path, value))
}

pub(crate) fn webview_profile_dir(uid: &str) -> Result<PathBuf> {
    ensure!(
        !uid.is_empty()
            && uid.len() <= 128
            && uid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid profile uid"
    );
    Ok(dirs::preinit_app_data_dir()?.join(WEBVIEW_PROFILE_DIR).join(uid))
}

async fn validate_remote_profile(uid: &str) -> Result<(SubscriptionLink, String)> {
    let profiles = Config::profiles().await.latest_arc();
    let profile = profiles.get_item(uid)?;
    ensure!(
        profile.itype.as_deref() == Some("remote"),
        "select a remote HTTPS profile"
    );
    let reference =
        SubscriptionLink::parse(profile.url.as_deref().context("subscription address is missing")?)?;
    let suggested_panel = profile
        .home
        .as_deref()
        .and_then(|home| validate_panel_url(home).ok())
        .unwrap_or_default();
    Ok((reference, suggested_panel))
}

fn upsert_binding<'a>(
    entries: &'a mut Vec<SubscriptionBinding>,
    uid: &str,
    reference: &SubscriptionLink,
    panel_url: &str,
    rotate_pairing_key: bool,
) -> Result<&'a mut SubscriptionBinding> {
    if let Some(pos) = entries.iter().position(|entry| entry.uid == uid) {
        let entry = &mut entries[pos];
        if rotate_pairing_key {
            let token_unused = server::random_token()?;
            entry.pairing_key = digest(&token_unused);
        }
        if !entry.verified {
            entry.initial_url = reference.digest();
            entry.source = reference.source.clone();
        }
        return Ok(entry);
    }
    let token_unused = server::random_token()?;
    entries.push(SubscriptionBinding {
        uid: uid.to_string(),
        pairing_key: digest(&token_unused),
        initial_url: reference.digest(),
        source: reference.source.clone(),
        verified: false,
        pending_reload: false,
        webview: Some(WebviewSyncConfig::new_default(panel_url.to_string())),
    });
    entries.last_mut().context("failed to insert binding")
}

pub(crate) async fn prepare_webview_setup(
    uid: &str,
    panel_url: &str,
    proxy_mode: WebviewProxyMode,
) -> Result<(String, WebviewProxyMode)> {
    let (reference, suggested_panel) = validate_remote_profile(uid).await?;
    let raw_panel = if panel_url.trim().is_empty() {
        suggested_panel.as_str()
    } else {
        panel_url
    };
    let normalized_panel = validate_panel_url(raw_panel)?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let entry = upsert_binding(&mut entries, uid, &reference, &normalized_panel, false)?;
    let wv = entry
        .webview
        .get_or_insert_with(|| WebviewSyncConfig::new_default(normalized_panel.clone()));
    wv.panel_url = normalized_panel.clone();
    wv.proxy_mode = proxy_mode;
    server::write_private_record(&path, &entries)?;
    Ok((normalized_panel, proxy_mode))
}

pub(crate) async fn save_webview_locator(
    uid: &str,
    locator: WebviewLocator,
    page_url: &str,
) -> Result<()> {
    locator.validate()?;
    let normalized_page = validate_panel_url(page_url)?;
    let (reference, _) = validate_remote_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let entry = upsert_binding(&mut entries, uid, &reference, &normalized_page, false)?;
    let wv = entry
        .webview
        .get_or_insert_with(|| WebviewSyncConfig::new_default(normalized_page.clone()));
    wv.enabled = true;
    wv.target_url = normalized_page.clone();
    if wv.panel_url.is_empty() {
        wv.panel_url = normalized_page;
    }
    wv.locator = Some(locator);
    wv.interval_minutes = wv.clamped_interval();
    wv.last_status = Some("checking".to_string());
    server::write_private_record(&path, &entries)?;
    Ok(())
}

pub(crate) async fn get_webview_check_target(
    uid: &str,
) -> Result<(WebviewLocator, String, WebviewProxyMode)> {
    let _guard = BINDING_WRITE.lock().await;
    let (_, entries) = bindings()?;
    let entry = entries
        .iter()
        .find(|entry| entry.uid == uid)
        .context("subscription sync is not configured")?;
    let wv = entry
        .webview
        .as_ref()
        .context("subscription sync is not configured")?;
    let locator = wv
        .locator
        .clone()
        .context("subscription control locator is not set")?;
    let raw_target = wv
        .effective_target_url()
        .context("subscription panel url is not set")?;
    let target_url = validate_panel_url(raw_target)?;
    Ok((locator, target_url, wv.proxy_mode))
}

pub(crate) async fn due_webview_uids() -> Result<Vec<String>> {
    let _guard = BINDING_WRITE.lock().await;
    let (_, entries) = bindings()?;
    let now = chrono::Utc::now().timestamp();
    let due = entries
        .into_iter()
        .filter_map(|entry| {
            let wv = entry.webview?;
            if !wv.enabled || wv.locator.is_none() || wv.effective_target_url().is_none() {
                return None;
            }
            let interval_secs = (wv.clamped_interval() * 60) as i64;
            let last = wv.last_checked_at.unwrap_or(0);
            (now.saturating_sub(last) >= interval_secs).then_some(entry.uid)
        })
        .collect();
    Ok(due)
}

pub(crate) async fn record_webview_outcome(uid: &str, status: &str) -> Result<()> {
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    if let Some(entry) = entries.iter_mut().find(|e| e.uid == uid) {
        let wv = entry
            .webview
            .get_or_insert_with(|| WebviewSyncConfig::new_default(String::new()));
        wv.last_status = Some(status.to_string());
        wv.last_checked_at = Some(chrono::Utc::now().timestamp());
        server::write_private_record(&path, &entries)?;
    }
    Ok(())
}

pub(crate) async fn status(uid: &str) -> Result<BrowserSubscriptionStatus> {
    let (_, suggested_panel) = validate_remote_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (_, entries) = bindings()?;
    if let Some(entry) = entries.iter().find(|e| e.uid == uid) {
        return Ok(entry.to_status(&suggested_panel));
    }
    Ok(BrowserSubscriptionStatus {
        paired: false,
        verified: false,
        webview_enabled: false,
        panel_url: suggested_panel,
        target_url: String::new(),
        proxy_mode: WebviewProxyMode::Direct,
        locator: None,
        interval_minutes: DEFAULT_INTERVAL_MINUTES,
        last_status: None,
        last_checked_at: None,
        checking: webview_sync::is_checking(),
    })
}

pub(crate) async fn update_webview_config(
    uid: &str,
    panel_url: Option<String>,
    proxy_mode: Option<WebviewProxyMode>,
    interval_minutes: Option<u64>,
) -> Result<BrowserSubscriptionStatus> {
    let (reference, suggested_panel) = validate_remote_profile(uid).await?;
    let normalized_panel = match panel_url {
        Some(raw) if raw.trim().is_empty() => Some(String::new()),
        Some(raw) => Some(validate_panel_url(&raw)?),
        None => None,
    };
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let fallback_for_new = normalized_panel
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&suggested_panel)
        .to_string();
    let entry = upsert_binding(&mut entries, uid, &reference, &fallback_for_new, false)?;
    let wv = entry
        .webview
        .get_or_insert_with(|| WebviewSyncConfig::new_default(fallback_for_new));
    if let Some(url) = normalized_panel {
        wv.panel_url = url;
    }
    if let Some(mode) = proxy_mode {
        wv.proxy_mode = mode;
    }
    if let Some(minutes) = interval_minutes {
        wv.interval_minutes = minutes.clamp(MIN_INTERVAL_MINUTES, MAX_INTERVAL_MINUTES);
    }
    let result = entry.to_status(&suggested_panel);
    server::write_private_record(&path, &entries)?;
    Ok(result)
}

pub(crate) async fn disable_webview(uid: &str, clear_session: bool) -> Result<BrowserSubscriptionStatus> {
    let (_, suggested_panel) = validate_remote_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let mut updated_status = BrowserSubscriptionStatus {
        paired: false,
        verified: false,
        webview_enabled: false,
        panel_url: suggested_panel.clone(),
        target_url: String::new(),
        proxy_mode: WebviewProxyMode::Direct,
        locator: None,
        interval_minutes: DEFAULT_INTERVAL_MINUTES,
        last_status: None,
        last_checked_at: None,
        checking: webview_sync::is_checking(),
    };
    if let Some(entry) = entries.iter_mut().find(|e| e.uid == uid) {
        if let Some(wv) = entry.webview.as_mut() {
            wv.enabled = false;
            wv.target_url.clear();
            wv.locator = None;
            wv.last_status = None;
            wv.last_checked_at = None;
        }
        updated_status = entry.to_status(&suggested_panel);
        server::write_private_record(&path, &entries)?;
    }
    if clear_session {
        let dir = webview_profile_dir(uid)?;
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    Ok(updated_status)
}

pub(crate) fn start_webview_scheduler() {
    webview_sync::start_scheduler();
}

pub(crate) async fn pair(uid: String) -> Result<BrowserSubscriptionPair> {
    let _guard = BINDING_WRITE.lock().await;
    let port = server::embedded_server_port()?;
    let (reference, _) = validate_remote_profile(&uid).await?;
    let token = server::random_token()?;
    let (path, mut entries) = bindings()?;
    let existing_webview = entries
        .iter()
        .find(|entry| entry.uid == uid)
        .and_then(|entry| entry.webview.clone());
    entries.retain(|entry| entry.uid != uid);
    entries.push(SubscriptionBinding {
        uid,
        pairing_key: digest(&token),
        initial_url: reference.digest(),
        source: reference.source,
        verified: false,
        pending_reload: false,
        webview: existing_webview,
    });
    server::write_private_record(&path, &entries)?;
    Ok(BrowserSubscriptionPair {
        endpoint: format!("http://127.0.0.1:{port}{ENDPOINT}"),
        token,
    })
}

pub(crate) async fn revoke(uid: &str) -> Result<()> {
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let count = entries.len();
    entries.retain(|entry| entry.uid != uid);
    if count != entries.len() {
        server::write_private_record(&path, &entries)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Check {
    Verify,
    Review,
    Match,
    Replace,
}

fn check(
    binding: &SubscriptionBinding,
    current: &SubscriptionLink,
    next: &SubscriptionLink,
    allow_base_domain_rotation: bool,
) -> Check {
    let same_logical_link = current.base_domain == next.base_domain
        && current.url.port() == next.url.port()
        && current.source.path == next.source.path
        && current.source.query == next.source.query;
    if !binding.verified {
        return if current.digest() == binding.initial_url && same_logical_link {
            Check::Verify
        } else {
            Check::Review
        };
    }
    if same_logical_link {
        return Check::Match;
    }
    if !allow_base_domain_rotation && base_domain(&binding.source.host) != next.base_domain {
        return Check::Review;
    }
    Check::Replace
}

async fn download_for_browser_sync(
    url: &str,
    option: Option<&PrfOption>,
    webview_proxy_mode: Option<WebviewProxyMode>,
) -> Result<crate::config::PrfItem> {
    let mut primary_option = option.cloned().unwrap_or_default();
    let has_explicit_proxy =
        primary_option.self_proxy.unwrap_or(false) || primary_option.with_proxy.unwrap_or(false);
    if !has_explicit_proxy && webview_proxy_mode == Some(WebviewProxyMode::Clash) {
        primary_option.self_proxy = Some(true);
    }
    match crate::config::PrfItem::from_browser_sync_url(url, Some(&primary_option)).await {
        Ok(item) => Ok(item),
        Err(first_err) if webview_proxy_mode.is_some() => {
            let mut fallback_option = option.cloned().unwrap_or_default();
            let used_proxy =
                primary_option.self_proxy.unwrap_or(false) || primary_option.with_proxy.unwrap_or(false);
            fallback_option.self_proxy = Some(!used_proxy);
            fallback_option.with_proxy = Some(false);
            crate::config::PrfItem::from_browser_sync_url(url, Some(&fallback_option))
                .await
                .map_err(|_| first_err)
        }
        Err(err) => Err(err),
    }
}

async fn reconcile_url_locked(
    path: &Path,
    entries: &mut [SubscriptionBinding],
    idx: usize,
    raw_url: &str,
    allow_base_domain_rotation: bool,
    webview_proxy_mode: Option<WebviewProxyMode>,
) -> (&'static str, Option<&'static str>) {
    let Ok(next) = SubscriptionLink::parse(raw_url) else {
        return ("needs_review", None);
    };
    let profiles = Config::profiles().await.latest_arc();
    let uid = entries[idx].uid.clone();
    let Ok(profile) = profiles.get_item(&uid) else {
        return ("needs_review", None);
    };
    let Some(previous) = profile.url.as_deref() else {
        return ("needs_review", None);
    };
    let Ok(current) = SubscriptionLink::parse(previous) else {
        return ("needs_review", None);
    };
    if profile.itype.as_deref() != Some("remote") {
        return ("needs_review", None);
    }

    match check(&entries[idx], &current, &next, allow_base_domain_rotation) {
        Check::Review => ("needs_review", None),
        Check::Verify => {
            entries[idx].verified = true;
            if server::write_private_record(path, &entries).is_ok() {
                ("verified", None)
            } else {
                ("error", Some("binding_unavailable"))
            }
        }
        Check::Match if entries[idx].pending_reload => {
            if !feat::refresh_browser_subscription(&uid).await {
                return ("saved", None);
            }
            entries[idx].pending_reload = false;
            if server::write_private_record(path, &entries).is_ok() {
                ("updated", None)
            } else {
                ("saved", None)
            }
        }
        Check::Match => ("unchanged", None),
        Check::Replace => {
            let Ok(item) = download_for_browser_sync(next.url.as_str(), profile.option.as_ref(), webview_proxy_mode).await
            else {
                return ("error", Some("download_failed"));
            };
            let Ok(applied) = feat::apply_browser_subscription(&uid, previous, item).await else {
                return ("error", Some("commit_failed"));
            };
            let source_changed = entries[idx].source != next.source;
            if source_changed {
                entries[idx].source = next.source;
            }
            if !applied {
                entries[idx].pending_reload = true;
                let _ = server::write_private_record(path, &entries);
                return ("saved", None);
            }
            if entries[idx].pending_reload || source_changed {
                entries[idx].pending_reload = false;
                let _ = server::write_private_record(path, &entries);
            }
            ("updated", None)
        }
    }
}

pub(crate) async fn reconcile_from_webview(uid: &str, raw_url: &str) -> String {
    let _guard = BINDING_WRITE.lock().await;
    let Ok((path, mut entries)) = bindings() else {
        return "binding_unavailable".to_string();
    };
    let Some(idx) = entries.iter().position(|entry| entry.uid == uid) else {
        return "needs_review".to_string();
    };
    let proxy_mode = entries[idx].webview.as_ref().map_or(WebviewProxyMode::Direct, |w| w.proxy_mode);
    let (status, code) = reconcile_url_locked(&path, &mut entries, idx, raw_url, true, Some(proxy_mode)).await;
    let label = code.unwrap_or(status).to_string();
    let wv = entries[idx]
        .webview
        .get_or_insert_with(|| WebviewSyncConfig::new_default(String::new()));
    wv.last_status = Some(label.clone());
    wv.last_checked_at = Some(chrono::Utc::now().timestamp());
    let _ = server::write_private_record(&path, &entries);
    label
}

pub(super) async fn reconcile(
    authorization: Option<&str>,
    url: &str,
) -> (warp::http::StatusCode, BrowserSubscriptionResponse) {
    use warp::http::StatusCode;

    let denied = || {
        (
            StatusCode::UNAUTHORIZED,
            BrowserSubscriptionResponse::error("unauthorized"),
        )
    };
    let unavailable = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            BrowserSubscriptionResponse::error("binding_unavailable"),
        )
    };
    let Some(token) = authorization.and_then(|header| header.strip_prefix("Bearer ")) else {
        return denied();
    };
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return denied();
    }

    let _guard = BINDING_WRITE.lock().await;
    let Ok((path, mut entries)) = bindings() else {
        return unavailable();
    };
    let key = digest(token);
    let Some(idx) = entries
        .iter()
        .position(|entry| keys_match(&key, &entry.pairing_key))
    else {
        return denied();
    };

    match reconcile_url_locked(&path, &mut entries, idx, url, false, None).await {
        (_, Some("binding_unavailable")) => unavailable(),
        (_, Some("download_failed")) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            BrowserSubscriptionResponse::error("download_failed"),
        ),
        (_, Some("commit_failed")) => (
            StatusCode::CONFLICT,
            BrowserSubscriptionResponse::error("commit_failed"),
        ),
        (_, Some(other)) => (StatusCode::INTERNAL_SERVER_ERROR, BrowserSubscriptionResponse::error(other)),
        (status, None) => (StatusCode::OK, BrowserSubscriptionResponse::status(status)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_supports_random_subdomains_v2board_queries_and_ports() -> Result<()> {
        let sspanel_initial = SubscriptionLink::parse("https://tcwwi.example.com/link/oldtoken?clash=1&extend=1")?;
        let sspanel_reordered = SubscriptionLink::parse("https://pksq4.example.com/link/oldtoken?extend=1&clash=1")?;
        let sspanel_rotated = SubscriptionLink::parse("https://abc12.example.com/link/newtoken?clash=1&extend=1")?;
        let sspanel_different =
            SubscriptionLink::parse("https://other.newdomain.xyz/link/newtoken?clash=1&extend=1")?;
        let mut binding = SubscriptionBinding {
            uid: "profile".into(),
            pairing_key: [0; 32],
            initial_url: sspanel_initial.digest(),
            source: sspanel_initial.source.clone(),
            verified: false,
            pending_reload: false,
            webview: None,
        };
        assert_eq!(check(&binding, &sspanel_initial, &sspanel_reordered, true), Check::Verify);
        assert_eq!(check(&binding, &sspanel_initial, &sspanel_rotated, true), Check::Review);
        assert_eq!(check(&binding, &sspanel_rotated, &sspanel_rotated, true), Check::Review);
        binding.verified = true;
        assert_eq!(check(&binding, &sspanel_initial, &sspanel_reordered, true), Check::Match);
        assert_eq!(check(&binding, &sspanel_initial, &sspanel_rotated, true), Check::Replace);
        assert_eq!(check(&binding, &sspanel_initial, &sspanel_different, false), Check::Review);
        assert_eq!(check(&binding, &sspanel_initial, &sspanel_different, true), Check::Replace);

        let v2b_initial = SubscriptionLink::parse("https://sub.airport.net:8443/api/v1/client/subscribe?token=abc123")?;
        let v2b_rotated = SubscriptionLink::parse("https://sub.airport.net:8443/api/v1/client/subscribe?token=xyz789")?;
        let mut v2b_binding = SubscriptionBinding {
            uid: "v2b".into(),
            pairing_key: [0; 32],
            initial_url: v2b_initial.digest(),
            source: v2b_initial.source.clone(),
            verified: false,
            pending_reload: false,
            webview: None,
        };
        assert_eq!(check(&v2b_binding, &v2b_initial, &v2b_initial, true), Check::Verify);
        v2b_binding.verified = true;
        assert_eq!(check(&v2b_binding, &v2b_initial, &v2b_rotated, true), Check::Replace);

        assert!(SubscriptionLink::parse("https://example.com/").is_err());
        assert!(SubscriptionLink::parse("http://example.com/sub?token=1").is_err());
        assert!(SubscriptionLink::parse("https://localhost/sub?token=1").is_err());
        assert_eq!(base_domain("rand5.sub-example.one"), "sub-example.one");
        assert_eq!(base_domain("sub.example.co.uk"), "example.co.uk");
        Ok(())
    }

    #[test]
    fn unwraps_clash_scheme_and_validates_panel_urls_and_locators() -> Result<()> {
        let scheme = "clash://install-config?url=https%3A%2F%2Fpanel.example.org%2Fsub%3Ftarget%3Dclash%26token%3Dabc";
        let link = SubscriptionLink::parse(scheme)?;
        assert_eq!(
            link.url.as_str(),
            "https://panel.example.org/sub?target=clash&token=abc"
        );
        assert_eq!(
            validate_panel_url("panel.example.org/#/dashboard")?,
            "https://panel.example.org/#/dashboard"
        );
        assert!(validate_panel_url("http://panel.example.org/user").is_err());
        assert!(validate_panel_url("https://localhost/user").is_err());
        assert!(validate_panel_url("https://192.168.1.1/user").is_err());
        assert!(
            WebviewLocator {
                selector: "div.dropdown-menu > a:nth-of-type(2)".into(),
                field: "click-copy".into(),
                trigger_selector: Some("button.dropdown-toggle".into()),
            }
            .validate()
            .is_ok()
        );
        assert!(
            WebviewLocator {
                selector: "a[href*=\"https://\"]".into(),
                field: "href".into(),
                trigger_selector: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            WebviewLocator {
                selector: "div.card > a".into(),
                field: "onclick".into(),
                trigger_selector: None,
            }
            .validate()
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn backward_compatible_binding_deserialization() -> Result<()> {
        let key = vec![1u8; 32];
        let initial = vec![2u8; 32];
        let old_json = serde_json::json!({
            "uid": "profile_uid_1",
            "pairing_key": key,
            "initial_url": initial,
            "source": { "host": "example.com", "query": [["clash", "3"], ["extend", "1"]] },
            "verified": true,
            "webview": {
                "enabled": true,
                "panel_url": "https://panel.example.com/user",
                "locator": { "selector": "a.copy-btn", "field": "click-copy" },
                "interval_minutes": 30
            }
        });
        let parsed: SubscriptionBinding = serde_json::from_value(old_json)?;
        assert!(!parsed.pending_reload);
        let status = parsed.to_status("");
        assert_eq!(status.panel_url, "https://panel.example.com/user");
        assert_eq!(status.proxy_mode, WebviewProxyMode::Direct);
        assert!(status.target_url.is_empty());
        assert_eq!(status.interval_minutes, DEFAULT_INTERVAL_MINUTES);
        Ok(())
    }
}
