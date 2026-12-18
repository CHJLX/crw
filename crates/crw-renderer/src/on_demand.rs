//! On-demand browser lifecycle for the `on_demand_cdp` renderer tier.
//!
//! The tier is an ordinary CDP renderer (`CdpRenderer`) wrapped with a small
//! lifecycle manager:
//!
//! * before a render, probe `GET /json/version`; if no browser answers, launch
//!   the configured Windows browser executable through WSL interop `cmd.exe`
//!   and wait for the endpoint to come up;
//! * create one crw-owned prompt/keepalive tab per active period. The tab shows
//!   a configurable page (`prompt_url`, or `prompt_file` for the default local
//!   HTML) and is tracked by the `targetId` returned from `Target.createTarget`;
//! * each render's own tab is created in the background (`background: true`)
//!   and closed when the render finishes, so an attached user browser never has
//!   its active tab/focus stolen;
//! * count in-flight renders on this tier; when the last one finishes, wait
//!   `idle_close_ms` and then close only that crw-owned prompt tab.
//!
//! The browser is never force-closed. It exits naturally when its last tab
//! closes, so a browser holding user-created tabs stays open and those tabs are
//! never touched. A browser that was already running when crw attached also
//! gets a prompt tab, but its existing tabs are left alone.

use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crw_core::config::OnDemandCdpLauncher;
use crw_core::error::{CrwError, CrwResult};

use crate::cdp_conn::CdpConnection;

const DEFAULT_CMD_PATH: &str = "/mnt/c/Windows/System32/cmd.exe";
const PROBE_INTERVAL: Duration = Duration::from_millis(150);
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

/// Shared launcher/lifecycle state for one on-demand browser tier.
pub struct OnDemandLauncher {
    cfg: LauncherCfg,
    version_url: String,
    client: reqwest::Client,
    resolved_cache: Arc<StdMutex<Option<String>>>,
    /// Serializes launch/wait/close transitions and guards the in-flight
    /// count against a close timer firing at the same instant a new render
    /// arrives. Never held across a render itself.
    transition: tokio::sync::Mutex<()>,
    inflight: AtomicUsize,
    /// `targetId` of the crw-owned prompt/keepalive tab. Created on the first
    /// acquire of an active period and closed by idle teardown. `None` means no
    /// prompt tab is currently owned.
    prompt_target: StdMutex<Option<String>>,
    close_epoch: AtomicU64,
}

#[derive(Debug, Clone)]
struct LauncherCfg {
    browser_path: String,
    profile_dir: Option<String>,
    headless: bool,
    extra_args: Vec<String>,
    startup_timeout: Duration,
    auto_close: bool,
    idle_close: Duration,
    prompt_url: Option<String>,
    prompt_file: String,
    /// Windows `cmd.exe` used to launch the browser from WSL.
    cmd_path: String,
    port: u16,
}

impl std::fmt::Debug for OnDemandLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnDemandLauncher")
            .field("browser_path", &self.cfg.browser_path)
            .field("profile_dir", &self.cfg.profile_dir)
            .field("headless", &self.cfg.headless)
            .field("port", &self.cfg.port)
            .field("auto_close", &self.cfg.auto_close)
            .field("idle_close_ms", &(self.cfg.idle_close.as_millis() as u64))
            .field("prompt_url", &self.cfg.prompt_url)
            .field("prompt_file", &self.cfg.prompt_file)
            .finish()
    }
}

/// RAII in-flight marker. Dropping it (success, error or cancellation) may arm
/// the idle-close timer for the browser.
pub struct OnDemandGuard {
    launcher: Arc<OnDemandLauncher>,
}

impl Drop for OnDemandGuard {
    fn drop(&mut self) {
        let this = Arc::clone(&self.launcher);
        this.release();
    }
}

impl OnDemandLauncher {
    /// Build a launcher from the typed config. Validates everything that would
    /// otherwise fail only at the first render (missing browser path, portless
    /// ws_url, unsafe quoting characters).
    pub fn from_config(
        cfg: &OnDemandCdpLauncher,
        ws_url: &str,
        resolved_cache: Arc<StdMutex<Option<String>>>,
    ) -> CrwResult<Arc<Self>> {
        if cfg.browser_path.trim().is_empty() {
            return Err(CrwError::ConfigError(
                "renderer.on_demand_cdp.launcher.enabled = true but \
                 launcher.browser_path is empty"
                    .into(),
            ));
        }
        reject_unsafe_arg("launcher.browser_path", &cfg.browser_path)?;
        if let Some(profile) = &cfg.profile_dir {
            reject_unsafe_arg("launcher.profile_dir", profile)?;
        }
        for (i, arg) in cfg.extra_args.iter().enumerate() {
            reject_unsafe_arg(&format!("launcher.extra_args[{i}]"), arg)?;
        }
        let parsed = url::Url::parse(ws_url).map_err(|e| {
            CrwError::ConfigError(format!(
                "renderer.on_demand_cdp.ws_url is not a valid URL: {e}"
            ))
        })?;
        let port = parsed.port().ok_or_else(|| {
            CrwError::ConfigError(
                "renderer.on_demand_cdp.ws_url must include an explicit port \
                 (e.g. ws://127.0.0.1:9222); it is also the browser's \
                 --remote-debugging-port"
                    .into(),
            )
        })?;
        let scheme = if parsed.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let version_url = format!("{scheme}://{host}:{port}/json/version");
        let cmd_path = cfg
            .cmd_path
            .clone()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(detect_cmd_path);
        let client = reqwest::Client::builder()
            .timeout(PROBE_TIMEOUT)
            .no_proxy()
            .build()
            .map_err(|e| CrwError::ConfigError(format!("on-demand probe client: {e}")))?;
        Ok(Arc::new(Self {
            cfg: LauncherCfg {
                browser_path: cfg.browser_path.clone(),
                profile_dir: cfg.profile_dir.clone(),
                headless: cfg.headless,
                extra_args: cfg.extra_args.clone(),
                startup_timeout: Duration::from_millis(cfg.startup_timeout_ms.max(1)),
                auto_close: cfg.auto_close,
                idle_close: Duration::from_millis(cfg.idle_close_ms),
                prompt_url: cfg.prompt_url.clone(),
                prompt_file: cfg.prompt_file.clone(),
                cmd_path,
                port,
            },
            version_url,
            client,
            resolved_cache,
            transition: tokio::sync::Mutex::new(()),
            inflight: AtomicUsize::new(0),
            prompt_target: StdMutex::new(None),
            close_epoch: AtomicU64::new(0),
        }))
    }

    /// Ensure the browser is reachable, install the crw-owned prompt tab, and
    /// register one in-flight render. The returned guard must be held for the
    /// duration of the render.
    pub async fn acquire(
        self: &Arc<Self>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<OnDemandGuard> {
        let _lock = self.transition.lock().await;
        if !self.probe_ready().await {
            tracing::info!(
                browser = %self.cfg.browser_path,
                port = self.cfg.port,
                "on_demand_cdp not reachable; launching"
            );
            self.launch().await?;
            // A fresh browser process cannot still own the previous prompt tab.
            *self.prompt_target.lock().unwrap() = None;
            let limit = self.cfg.startup_timeout.min(deadline.remaining());
            if limit.is_zero() {
                return Err(CrwError::Timeout(
                    self.cfg.startup_timeout.as_millis() as u64
                ));
            }
            // No prompt tab exists yet, so there is nothing to clean up if the
            // browser never becomes ready.
            self.wait_ready(limit).await?;
            tracing::info!(port = self.cfg.port, "on_demand_cdp ready");
            // crw launched this browser: create the prompt tab, then drop the
            // browser's startup blank tab so the prompt is the only keepalive.
            self.ensure_prompt_tab(true).await?;
        } else {
            // User-launched browser: add a background prompt tab, leave every
            // existing tab and window untouched.
            self.ensure_prompt_tab(false).await?;
        }
        // Cancels any pending idle-close timer and marks a render in flight.
        self.close_epoch.fetch_add(1, Ordering::SeqCst);
        self.inflight.fetch_add(1, Ordering::SeqCst);
        Ok(OnDemandGuard {
            launcher: Arc::clone(self),
        })
    }

    fn release(self: &Arc<Self>) {
        let prev = self.inflight.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            self.schedule_idle_close();
        }
    }

    /// Arm the idle-close timer. Caller must have verified no render is in
    /// flight (or be the transition that just made it idle).
    fn schedule_idle_close(self: &Arc<Self>) {
        if !self.cfg.auto_close {
            return;
        }
        let epoch = self.close_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let this = Arc::clone(self);
        let delay = self.cfg.idle_close;
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if this.close_epoch.load(Ordering::SeqCst) != epoch
                || this.inflight.load(Ordering::SeqCst) != 0
            {
                return;
            }
            let _lock = this.transition.lock().await;
            if this.close_epoch.load(Ordering::SeqCst) != epoch
                || this.inflight.load(Ordering::SeqCst) != 0
            {
                return;
            }
            // Close only the prompt tab crw created. Never force-close the
            // browser: if user-created tabs remain, the browser stays open;
            // otherwise closing the last tab makes it exit naturally.
            let Some(target_id) = this.prompt_target.lock().unwrap().take() else {
                return;
            };
            if !this.probe_ready().await {
                *this.resolved_cache.lock().unwrap() = None;
                tracing::info!(port = this.cfg.port, "on_demand_cdp browser already exited");
                return;
            }
            match this.close_target(&target_id).await {
                Ok(()) => {
                    *this.resolved_cache.lock().unwrap() = None;
                    tracing::info!(
                        port = this.cfg.port,
                        "on_demand_cdp prompt tab closed after idle"
                    );
                }
                Err(e) => {
                    // The user may have closed the prompt tab already, or the
                    // browser vanished while idle. Either way there is nothing
                    // left for crw to own.
                    *this.resolved_cache.lock().unwrap() = None;
                    tracing::debug!(
                        port = this.cfg.port,
                        target_id,
                        error = %e,
                        "on_demand_cdp prompt tab close skipped"
                    );
                }
            }
        });
    }

    async fn probe_ready(&self) -> bool {
        let Ok(resp) = self.client.get(&self.version_url).send().await else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            return false;
        };
        body.get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .is_some()
    }

    async fn launch(&self) -> CrwResult<()> {
        let args = build_browser_args(
            self.cfg.profile_dir.as_deref(),
            self.cfg.port,
            self.cfg.headless,
            &self.cfg.extra_args,
        )?;
        let cmd_path = self.cfg.cmd_path.clone();
        let browser_path = self.cfg.browser_path.clone();
        // `start "" /b <browser> ...`: the empty quoted argument is the window
        // title, so cmd treats the next argument as the program. Args are
        // separate argv entries so interop quotes paths with spaces for
        // Windows correctly. Spawn without waiting for cmd.exe to exit: under
        // WSL interop the launcher stays alive as long as the browser does.
        let mut cmd = std::process::Command::new(&cmd_path);
        if Path::new("/mnt/c/Windows").is_dir() {
            cmd.current_dir("/mnt/c/Windows");
        }
        cmd.arg("/c")
            .arg("start")
            .arg("")
            .arg("/b")
            .arg(&browser_path)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().map_err(|e| {
            CrwError::RendererError(format!(
                "failed to run {} to launch on_demand_cdp: {e}",
                self.cfg.cmd_path
            ))
        })?;
        let pid = child.id();
        // Reap the launcher process when the browser exits so a long-lived
        // server does not accumulate zombies.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        tracing::info!(
            pid,
            browser = %self.cfg.browser_path,
            "on_demand_cdp launch requested"
        );
        Ok(())
    }

    async fn wait_ready(&self, limit: Duration) -> CrwResult<()> {
        let started = Instant::now();
        loop {
            if self.probe_ready().await {
                return Ok(());
            }
            if started.elapsed() >= limit {
                return Err(CrwError::Timeout(limit.as_millis() as u64));
            }
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
    }

    /// Create the crw-owned prompt/keepalive tab if this active period does not
    /// have one yet. `close_startup_blank` is true only when crw just launched
    /// the browser: in that case the browser's initial blank tab is closed after
    /// the prompt tab exists, leaving the prompt as the keepalive tab.
    async fn ensure_prompt_tab(self: &Arc<Self>, close_startup_blank: bool) -> CrwResult<()> {
        if self.prompt_target.lock().unwrap().is_some() {
            return Ok(());
        }
        let prompt_url = self.prompt_url();
        let ws_url = self.browser_ws_url().await?;
        let conn = CdpConnection::connect(&ws_url, Duration::from_secs(5)).await?;
        // Snapshot the startup blank tab(s) before adding the prompt tab, so the
        // new prompt tab can never be mistaken for one of them.
        let startup_blanks = if close_startup_blank {
            match list_page_targets(&conn, Duration::from_secs(5)).await {
                Ok(pages) => pages
                    .into_iter()
                    .filter(|(_, url)| is_blank_page_url(url))
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>(),
                Err(e) => {
                    tracing::debug!(error = %e, "on_demand_cdp startup tab lookup failed");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let params = if close_startup_blank {
            serde_json::json!({ "url": prompt_url })
        } else {
            // User-launched browser: add the prompt as a background tab so it
            // does not steal focus from whatever the user is doing.
            serde_json::json!({ "url": prompt_url, "background": true })
        };
        let result = conn
            .send_recv("Target.createTarget", params, None, Duration::from_secs(5))
            .await;
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.close()).await;
                return Err(CrwError::RendererError(format!(
                    "on_demand_cdp could not create prompt tab: {e}"
                )));
            }
        };
        let Some(target_id) = result
            .get("targetId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
        else {
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.close()).await;
            return Err(CrwError::RendererError(format!(
                "on_demand_cdp prompt tab create returned no targetId: {result}"
            )));
        };
        *self.prompt_target.lock().unwrap() = Some(target_id.clone());
        tracing::info!(
            port = self.cfg.port,
            target_id,
            prompt_url = %prompt_url,
            "on_demand_cdp prompt tab created"
        );
        for blank in startup_blanks {
            if let Err(e) = send_close_target(&conn, &blank).await {
                tracing::debug!(
                    target_id = blank,
                    error = %e,
                    "on_demand_cdp startup tab close skipped"
                );
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.close()).await;
        Ok(())
    }

    /// URL for the prompt tab: the configured override, else a browser-visible
    /// URL for `prompt_file`, else `about:blank` if the file cannot be resolved.
    fn prompt_url(&self) -> String {
        resolve_prompt_url(&self.cfg.prompt_url, &self.cfg.prompt_file)
    }

    async fn browser_ws_url(&self) -> CrwResult<String> {
        let resp = self
            .client
            .get(&self.version_url)
            .send()
            .await
            .map_err(|e| CrwError::RendererError(format!("on_demand_cdp probe: {e}")))?;
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| CrwError::RendererError(format!("on_demand_cdp probe parse: {e}")))?;
        body.get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                CrwError::RendererError(
                    "on_demand_cdp /json/version has no webSocketDebuggerUrl".into(),
                )
            })
    }

    async fn close_target(&self, target_id: &str) -> CrwResult<()> {
        let ws_url = self.browser_ws_url().await?;
        let conn = CdpConnection::connect(&ws_url, Duration::from_secs(5)).await?;
        let result = send_close_target(&conn, target_id).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.close()).await;
        result
    }
}

async fn list_page_targets(
    conn: &CdpConnection,
    timeout: Duration,
) -> CrwResult<Vec<(String, String)>> {
    let resp = conn
        .send_recv("Target.getTargets", serde_json::json!({}), None, timeout)
        .await?;
    Ok(resp
        .get("targetInfos")
        .and_then(|v| v.as_array())
        .map(|infos| {
            infos
                .iter()
                .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                .filter_map(|t| {
                    Some((
                        t.get("targetId")?.as_str()?.to_string(),
                        t.get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default())
}

async fn send_close_target(conn: &CdpConnection, target_id: &str) -> CrwResult<()> {
    conn.send_recv(
        "Target.closeTarget",
        serde_json::json!({ "targetId": target_id }),
        None,
        Duration::from_secs(5),
    )
    .await
    .map(|_| ())
}

/// Pick the prompt tab URL: explicit `prompt_url` wins; otherwise resolve
/// `prompt_file` to a browser-accessible `file://` URL; if that fails, keep the
/// lifecycle working with `about:blank` and warn.
fn resolve_prompt_url(prompt_url: &Option<String>, prompt_file: &str) -> String {
    if let Some(url) = prompt_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return url.to_string();
    }
    match prompt_file_url(prompt_file) {
        Some(url) => url,
        None => {
            tracing::warn!(
                prompt_file,
                "on_demand_cdp prompt_file could not be resolved; using about:blank"
            );
            "about:blank".to_string()
        }
    }
}

/// Resolve `prompt_file` to a URL the browser can open. Relative paths are
/// resolved from crw's working directory; the file must exist.
fn prompt_file_url(file: &str) -> Option<String> {
    let file = file.trim();
    if file.is_empty() {
        return None;
    }
    let path = Path::new(file);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let abs = std::fs::canonicalize(abs).ok()?;
    let abs_str = abs.to_string_lossy();
    let distro = std::env::var("WSL_DISTRO_NAME").ok();
    let mut url = file_url_for_path(&abs_str, distro.as_deref());
    // Cache-bust so editing the prompt HTML takes effect on the next task
    // without restarting crw.
    if let Ok(modified) = std::fs::metadata(&abs).and_then(|m| m.modified())
        && let Ok(age) = modified.duration_since(UNIX_EPOCH)
    {
        url.push_str(&format!("?v={}", age.as_secs()));
    }
    Some(url)
}

/// Map an absolute filesystem path to a URL a browser can open.
///
/// * `/mnt/<drive>/...` -> `file:///<Drive>:/...` (Windows drive mount)
/// * other absolute paths in WSL -> `file://wsl.localhost/<distro>/...`
/// * elsewhere -> `file://<path>` (browser on the same host)
fn file_url_for_path(abs: &str, wsl_distro: Option<&str>) -> String {
    if let Some(rest) = abs.strip_prefix("/mnt/") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b'/' && bytes[0].is_ascii_alphabetic() {
            let drive = (bytes[0] as char).to_ascii_uppercase();
            return format!("file:///{drive}:/{}", encode_url_path(&rest[2..]));
        }
    }
    if let Some(distro) = wsl_distro.map(str::trim).filter(|d| !d.is_empty()) {
        return format!(
            "file://wsl.localhost/{}/{}",
            encode_url_path(distro),
            encode_url_path(abs.trim_start_matches('/'))
        );
    }
    format!("file://{}", encode_url_path(abs))
}

/// Percent-encode a path for a `file://` URL while keeping `/` and `:`
/// structural. Non-ASCII (e.g. a Chinese filename) becomes UTF-8 escapes.
fn encode_url_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/' | b':') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Whether a page target is a browser-generated blank/new-tab page. Used at
/// startup to identify the browser's initial blank tab (safe to close after
/// creating crw's prompt tab). Allowlist only: anything unknown is treated as
/// a real page and left alone.
fn is_blank_page_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Drop `#fragment` / `?query`: `about:blank#blocked` is still blank.
    let base = trimmed.split(['#', '?']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "about:blank"
            | "data:,"
            | "chrome://newtab"
            | "chrome://newtab/"
            | "chrome://new-tab-page"
            | "chrome://new-tab-page/"
            | "edge://newtab"
            | "edge://newtab/"
            | "edge://new-tab-page"
            | "edge://new-tab-page/"
            | "edge://ntp"
            | "edge://ntp/"
            // Edge/Chrome new-tab page after its internal redirect.
            | "chrome-search://local-ntp/local-ntp.html"
    )
}

fn detect_cmd_path() -> String {
    if Path::new(DEFAULT_CMD_PATH).exists() {
        DEFAULT_CMD_PATH.to_string()
    } else {
        "cmd.exe".to_string()
    }
}

fn reject_unsafe_arg(field: &str, value: &str) -> CrwResult<()> {
    if value.contains('"') || value.contains('\n') || value.contains('\r') {
        return Err(CrwError::ConfigError(format!(
            "{field} must not contain double quotes or newlines"
        )));
    }
    Ok(())
}

/// Browser CLI args (without the executable path or `cmd /c start` prefix).
fn build_browser_args(
    profile_dir: Option<&str>,
    port: u16,
    headless: bool,
    extra_args: &[String],
) -> CrwResult<Vec<String>> {
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        "--remote-allow-origins=*".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ];
    if let Some(profile) = profile_dir {
        reject_unsafe_arg("launcher.profile_dir", profile)?;
        args.push(format!("--user-data-dir={profile}"));
    }
    if headless {
        args.push("--headless=new".to_string());
    }
    for arg in extra_args {
        reject_unsafe_arg("launcher.extra_args", arg)?;
        args.push(arg.clone());
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_page_urls_are_detected_and_unknown_ones_are_not() {
        for url in [
            "",
            "about:blank",
            "about:blank#blocked",
            "Chrome://newtab/?x=1",
            "edge://newtab/",
            "edge://new-tab-page/",
            "chrome://new-tab-page/",
            "chrome-search://local-ntp/local-ntp.html",
            "data:,",
        ] {
            assert!(is_blank_page_url(url), "{url:?} should count as blank");
        }
        for url in [
            "https://example.com/",
            "edge://settings/",
            "chrome://extensions/",
            "file:///C:/Users/",
            "edge://newtabx/",
        ] {
            assert!(!is_blank_page_url(url), "{url:?} should count as non-blank");
        }
    }

    #[test]
    fn prompt_file_path_maps_to_browser_accessible_file_url() {
        assert_eq!(
            file_url_for_path("/mnt/c/Users/Some User/提示.html", Some("Ubuntu")),
            "file:///C:/Users/Some%20User/%E6%8F%90%E7%A4%BA.html"
        );
        assert_eq!(
            file_url_for_path(
                "/home/hermes/crw/config/on_demand_cdp_prompt.html",
                Some("hermes")
            ),
            "file://wsl.localhost/hermes/home/hermes/crw/config/on_demand_cdp_prompt.html"
        );
        assert_eq!(
            file_url_for_path("/home/user/a.html", None),
            "file:///home/user/a.html"
        );
        assert_eq!(prompt_file_url(""), None);
        assert_eq!(prompt_file_url("/nonexistent/crw-prompt.html"), None);
    }

    #[test]
    fn default_prompt_config_points_at_shipped_html() {
        let cfg = OnDemandCdpLauncher::default();
        assert_eq!(cfg.prompt_file, "config/on_demand_cdp_prompt.html");
        assert_eq!(cfg.prompt_url, None);
    }

    #[test]
    fn prompt_url_overrides_file_and_missing_file_falls_back_to_blank() {
        assert_eq!(
            resolve_prompt_url(
                &Some("  https://example.com/prompt  ".into()),
                "/does/not/exist.html"
            ),
            "https://example.com/prompt"
        );
        assert_eq!(
            resolve_prompt_url(&Some("   ".into()), "/does/not/exist.html"),
            "about:blank"
        );
        assert_eq!(
            resolve_prompt_url(&None, "/does/not/exist.html"),
            "about:blank"
        );
    }

    #[test]
    fn shipped_default_prompt_page_exists() {
        // The repo's default prompt_file is relative to the workspace root.
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/on_demand_cdp_prompt.html");
        assert!(
            path.is_file(),
            "missing default prompt page: {}",
            path.display()
        );
        let html = std::fs::read_to_string(&path).unwrap();
        assert!(html.contains("crw 正在执行抓取任务"));
        assert!(html.contains("prompt_url"));
    }

    #[test]
    fn args_map_port_profile_and_extra() {
        let args = build_browser_args(
            Some(r"D:\Disk_E\Edge"),
            9222,
            false,
            &["--disable-popup-blocking".to_string()],
        )
        .unwrap();
        assert!(args.contains(&"--remote-debugging-port=9222".to_string()));
        assert!(args.contains(&r"--user-data-dir=D:\Disk_E\Edge".to_string()));
        assert!(args.contains(&"--disable-popup-blocking".to_string()));
        assert!(!args.contains(&"--headless=new".to_string()));
    }

    #[test]
    fn args_add_headless_and_keep_spaces_in_single_arg() {
        let args = build_browser_args(Some(r"D:\My Edge\Profile"), 9333, true, &[]).unwrap();
        assert!(args.contains(&r"--user-data-dir=D:\My Edge\Profile".to_string()));
        assert!(args.contains(&"--remote-debugging-port=9333".to_string()));
        assert!(args.contains(&"--headless=new".to_string()));
    }

    #[test]
    fn args_reject_quote_injection() {
        assert!(build_browser_args(None, 9222, false, &["x\" & calc".into()]).is_err());
        assert!(
            OnDemandLauncher::from_config(
                &OnDemandCdpLauncher {
                    enabled: true,
                    browser_path: "C:\\a\"b.exe".into(),
                    ..Default::default()
                },
                "ws://127.0.0.1:9222",
                Arc::new(StdMutex::new(None)),
            )
            .is_err()
        );
    }

    #[test]
    fn from_config_requires_explicit_port() {
        let cache = Arc::new(StdMutex::new(None));
        let cfg = OnDemandCdpLauncher {
            enabled: true,
            browser_path: r"C:\Edge\msedge.exe".into(),
            ..Default::default()
        };
        assert!(OnDemandLauncher::from_config(&cfg, "ws://127.0.0.1", cache.clone()).is_err());
        assert!(OnDemandLauncher::from_config(&cfg, "ws://127.0.0.1:9222", cache).is_ok());
    }
}
