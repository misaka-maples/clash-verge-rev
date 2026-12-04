use super::{dirs, server, webview_sync};
use crate::{config::Config, feat};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{io::ErrorKind, path::Path, path::PathBuf};
use tauri::Url;

pub(crate) const LOGIN_WINDOW_LABEL: &str = "browser-sync-login";
pub(crate) const WORKER_WINDOW_LABEL: &str = "browser-sync-worker";
pub(crate) const DEFAULT_PANEL_URL: &str = "https://ikuuu.top/user";
pub(crate) const DEFAULT_INTERVAL_MINUTES: u64 = 30;
const MIN_INTERVAL_MINUTES: u64 = 5;
const MAX_INTERVAL_MINUTES: u64 = 1440;

const ENDPOINT: &str = "/commands/browser-sync";
const BINDINGS_FILE: &str = "browser-subscriptions.json";
const WEBVIEW_PROFILE_DIR: &str = "webview-sync-profile";
static BINDING_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Serialize, specta::Type)]
pub struct BrowserSubscriptionPair {
    pub endpoint: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, specta::Type)]
pub struct WebviewLocator {
    pub selector: String,
    pub field: String,
}

impl WebviewLocator {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            !self.selector.is_empty()
                && self.selector.len() <= 512
                && !self.selector.bytes().any(|b| b < 0x20 || b == 0x7f)
                && !self.selector.contains("://")
                && !has_attr_value_matcher(&self.selector),
            "invalid webview locator selector"
        );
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
    pub locator: Option<WebviewLocator>,
    pub interval_minutes: u64,
    pub last_status: Option<String>,
    pub last_checked_at: Option<i64>,
}

impl WebviewSyncConfig {
    fn new_default() -> Self {
        Self {
            enabled: false,
            panel_url: DEFAULT_PANEL_URL.to_string(),
            locator: None,
            interval_minutes: DEFAULT_INTERVAL_MINUTES,
            last_status: None,
            last_checked_at: None,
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
    query: Vec<(String, String)>,
}

struct SubscriptionLink {
    url: Url,
    source: SubscriptionSource,
    token: String,
    base_domain: String,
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
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none(),
            "unsupported subscription origin"
        );
        let host = url.domain().context("subscription address has no DNS name")?.to_owned();
        let token = url
            .path()
            .strip_prefix("/link/")
            .context("unsupported subscription path")?
            .to_owned();
        ensure!(
            (8..=160).contains(&token.len())
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "unsupported subscription path"
        );
        let mut query: Vec<_> = url.query_pairs().into_owned().collect();
        query.sort_unstable();
        ensure!(
            query.len() == 2 && query[0].0 == "clash" && query[1].0 == "extend",
            "unsupported iKuuu subscription format"
        );
        url.query_pairs_mut().clear().extend_pairs(&query);
        let base_domain = base_domain(&host);
        Ok(Self {
            url,
            source: SubscriptionSource { host, query },
            token,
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
    fn to_status(&self) -> BrowserSubscriptionStatus {
        let wv = self.webview.as_ref();
        BrowserSubscriptionStatus {
            paired: true,
            verified: self.verified,
            webview_enabled: wv.is_some_and(|w| w.enabled),
            panel_url: wv
                .map(|w| w.panel_url.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_PANEL_URL)
                .to_string(),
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

async fn validate_ikuuu_profile(uid: &str) -> Result<SubscriptionLink> {
    let profiles = Config::profiles().await.latest_arc();
    let profile = profiles.get_item(uid)?;
    ensure!(
        profile.itype.as_deref() == Some("remote"),
        "select a remote iKuuu profile"
    );
    ensure!(
        [&profile.name, &profile.desc, &profile.home]
            .into_iter()
            .filter_map(|text| text.as_deref())
            .any(|text| text.to_ascii_lowercase().contains("ikuuu")),
        "select an iKuuu profile"
    );
    SubscriptionLink::parse(profile.url.as_deref().context("subscription address is missing")?)
}

fn upsert_binding<'a>(
    entries: &'a mut Vec<SubscriptionBinding>,
    uid: &str,
    reference: &SubscriptionLink,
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
        webview: Some(WebviewSyncConfig::new_default()),
    });
    entries.last_mut().context("failed to insert binding")
}

pub(crate) async fn ensure_webview_binding(uid: &str) -> Result<()> {
    let reference = validate_ikuuu_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let entry = upsert_binding(&mut entries, uid, &reference, false)?;
    if entry.webview.is_none() {
        entry.webview = Some(WebviewSyncConfig::new_default());
    }
    server::write_private_record(&path, &entries)?;
    Ok(())
}

pub(crate) async fn save_webview_locator(uid: &str, locator: WebviewLocator) -> Result<()> {
    locator.validate()?;
    let reference = validate_ikuuu_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let entry = upsert_binding(&mut entries, uid, &reference, false)?;
    let wv = entry.webview.get_or_insert_with(WebviewSyncConfig::new_default);
    wv.enabled = true;
    wv.panel_url = DEFAULT_PANEL_URL.to_string();
    wv.locator = Some(locator);
    wv.interval_minutes = wv.clamped_interval();
    wv.last_status = Some("checking".to_string());
    server::write_private_record(&path, &entries)?;
    Ok(())
}

pub(crate) async fn get_webview_locator(uid: &str) -> Result<WebviewLocator> {
    let _guard = BINDING_WRITE.lock().await;
    let (_, entries) = bindings()?;
    let entry = entries
        .iter()
        .find(|entry| entry.uid == uid)
        .context("subscription sync is not configured")?;
    entry
        .webview
        .as_ref()
        .and_then(|w| w.locator.clone())
        .context("subscription control locator is not set")
}

pub(crate) async fn due_webview_uids() -> Result<Vec<String>> {
    let _guard = BINDING_WRITE.lock().await;
    let (_, entries) = bindings()?;
    let now = chrono::Utc::now().timestamp();
    let due = entries
        .into_iter()
        .filter_map(|entry| {
            let wv = entry.webview?;
            if !wv.enabled || wv.locator.is_none() {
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
        let wv = entry.webview.get_or_insert_with(WebviewSyncConfig::new_default);
        wv.last_status = Some(status.to_string());
        wv.last_checked_at = Some(chrono::Utc::now().timestamp());
        server::write_private_record(&path, &entries)?;
    }
    Ok(())
}

pub(crate) async fn status(uid: &str) -> Result<BrowserSubscriptionStatus> {
    let _ = validate_ikuuu_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (_, entries) = bindings()?;
    if let Some(entry) = entries.iter().find(|e| e.uid == uid) {
        return Ok(entry.to_status());
    }
    Ok(BrowserSubscriptionStatus {
        paired: false,
        verified: false,
        webview_enabled: false,
        panel_url: DEFAULT_PANEL_URL.to_string(),
        locator: None,
        interval_minutes: DEFAULT_INTERVAL_MINUTES,
        last_status: None,
        last_checked_at: None,
        checking: webview_sync::is_checking(),
    })
}

pub(crate) async fn set_webview_interval(uid: &str, minutes: u64) -> Result<BrowserSubscriptionStatus> {
    let reference = validate_ikuuu_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let entry = upsert_binding(&mut entries, uid, &reference, false)?;
    let wv = entry.webview.get_or_insert_with(WebviewSyncConfig::new_default);
    wv.interval_minutes = minutes.clamp(MIN_INTERVAL_MINUTES, MAX_INTERVAL_MINUTES);
    let result = entry.to_status();
    server::write_private_record(&path, &entries)?;
    Ok(result)
}

pub(crate) async fn disable_webview(uid: &str, clear_session: bool) -> Result<BrowserSubscriptionStatus> {
    let _ = validate_ikuuu_profile(uid).await?;
    let _guard = BINDING_WRITE.lock().await;
    let (path, mut entries) = bindings()?;
    let mut updated_status = BrowserSubscriptionStatus {
        paired: false,
        verified: false,
        webview_enabled: false,
        panel_url: DEFAULT_PANEL_URL.to_string(),
        locator: None,
        interval_minutes: DEFAULT_INTERVAL_MINUTES,
        last_status: None,
        last_checked_at: None,
        checking: webview_sync::is_checking(),
    };
    if let Some(entry) = entries.iter_mut().find(|e| e.uid == uid) {
        if let Some(wv) = entry.webview.as_mut() {
            wv.enabled = false;
            wv.locator = None;
            wv.last_status = None;
            wv.last_checked_at = None;
        }
        updated_status = entry.to_status();
        server::write_private_record(&path, &entries)?;
    }
    let any_webview_active = entries
        .iter()
        .any(|entry| entry.webview.as_ref().is_some_and(|w| w.enabled));
    if clear_session && !any_webview_active {
        let dir = dirs::preinit_app_data_dir()?.join(WEBVIEW_PROFILE_DIR);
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
    let reference = validate_ikuuu_profile(&uid).await?;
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
    if binding.source.query != current.source.query || binding.source.query != next.source.query {
        return Check::Review;
    }
    let binding_base = base_domain(&binding.source.host);
    let same_logical_link = current.token == next.token && current.base_domain == next.base_domain;
    if !binding.verified {
        return if binding_base == current.base_domain
            && current.base_domain == next.base_domain
            && same_logical_link
            && current.digest() == binding.initial_url
        {
            Check::Verify
        } else {
            Check::Review
        };
    }
    if same_logical_link {
        return Check::Match;
    }
    if !allow_base_domain_rotation && binding_base != next.base_domain {
        return Check::Review;
    }
    Check::Replace
}

async fn reconcile_url_locked(
    path: &Path,
    entries: &mut [SubscriptionBinding],
    idx: usize,
    raw_url: &str,
    allow_base_domain_rotation: bool,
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
            let download =
                crate::config::PrfItem::from_browser_sync_url(next.url.as_str(), profile.option.as_ref()).await;
            let Ok(item) = download else {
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
    let (status, code) = reconcile_url_locked(&path, &mut entries, idx, raw_url, true).await;
    let label = code.unwrap_or(status).to_string();
    let wv = entries[idx]
        .webview
        .get_or_insert_with(WebviewSyncConfig::new_default);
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

    match reconcile_url_locked(&path, &mut entries, idx, url, false).await {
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
    fn pairing_requires_an_exact_first_match_and_keeps_the_origin() -> Result<()> {
        let initial = SubscriptionLink::parse("https://tcwwi.example.com/link/oldtoken?clash=1&extend=1")?;
        let reordered = SubscriptionLink::parse("https://pksq4.example.com/link/oldtoken?extend=1&clash=1")?;
        let rotated = SubscriptionLink::parse("https://abc12.example.com/link/newtoken?clash=1&extend=1")?;
        let different = SubscriptionLink::parse("https://other.newdomain.xyz/link/newtoken?clash=1&extend=1")?;
        let mut binding = SubscriptionBinding {
            uid: "profile".into(),
            pairing_key: [0; 32],
            initial_url: initial.digest(),
            source: initial.source.clone(),
            verified: false,
            pending_reload: false,
            webview: None,
        };
        assert_eq!(check(&binding, &initial, &reordered, true), Check::Verify);
        assert_eq!(check(&binding, &initial, &rotated, true), Check::Review);
        assert_eq!(check(&binding, &rotated, &rotated, true), Check::Review);
        binding.verified = true;
        assert_eq!(check(&binding, &initial, &reordered, true), Check::Match);
        assert_eq!(check(&binding, &initial, &rotated, true), Check::Replace);
        assert_eq!(check(&binding, &initial, &different, false), Check::Review);
        assert_eq!(check(&binding, &initial, &different, true), Check::Replace);
        assert!(SubscriptionLink::parse("https://example.com/link/abcd/efgh?clash=1&extend=1").is_err());
        assert_eq!(base_domain("rand5.sub-example.one"), "sub-example.one");
        assert_eq!(base_domain("sub.example.co.uk"), "example.co.uk");
        Ok(())
    }

    #[test]
    fn unwraps_clash_scheme_and_validates_locators() -> Result<()> {
        let scheme = "clash://install-config?url=https%3A%2F%2Fexample.com%2Flink%2Foldtoken123%3Fclash%3D3%26extend%3D1";
        let link = SubscriptionLink::parse(scheme)?;
        assert_eq!(
            link.url.as_str(),
            "https://example.com/link/oldtoken123?clash=3&extend=1"
        );
        assert!(
            WebviewLocator {
                selector: "div.dropdown-menu > a:nth-of-type(2)".into(),
                field: "click-copy".into(),
            }
            .validate()
            .is_ok()
        );
        assert!(
            WebviewLocator {
                selector: "a[href*=\"https://\"]".into(),
                field: "href".into(),
            }
            .validate()
            .is_err()
        );
        assert!(
            WebviewLocator {
                selector: "div.card > a".into(),
                field: "onclick".into(),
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
            "verified": true
        });
        let parsed: SubscriptionBinding = serde_json::from_value(old_json)?;
        assert!(!parsed.pending_reload);
        assert!(parsed.webview.is_none());
        assert_eq!(parsed.to_status().interval_minutes, DEFAULT_INTERVAL_MINUTES);
        Ok(())
    }
}
