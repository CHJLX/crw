//! On-demand browser lifecycle for the `on_demand_browser` renderer tier.
//!
//! The tier is an ordinary CDP renderer (`CdpRenderer`) wrapped with a small
//! lifecycle manager:
//!
//! * before a render, probe `GET /json/version`; if no browser answers, launch
//!   the configured browser executable and wait for the endpoint to come up.
//!   A POSIX `browser_path` (e.g. `/usr/bin/chromium`) is spawned directly;
//!   a Windows path (`C:\...`) is launched through WSL interop `cmd.exe`;
//! * count in-flight renders on this tier; when the last one finishes, wait
//!   `idle_close_ms` and then ask the browser to exit via CDP `Browser.close`.
//!
//! Only browsers crw launched are closed by default; `close_external = true`
//! also closes an instance that was already running when crw attached.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use crw_core::config::OnDemandBrowserLauncher;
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
    launched_by_us: AtomicBool,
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
    close_external: bool,
    /// True for a Windows executable path launched via `cmd.exe` from WSL;
    /// false for a Linux executable spawned directly.
    windows_launch: bool,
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
            .field("close_external", &self.cfg.close_external)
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
        cfg: &OnDemandBrowserLauncher,
        ws_url: &str,
        resolved_cache: Arc<StdMutex<Option<String>>>,
    ) -> CrwResult<Arc<Self>> {
        if cfg.browser_path.trim().is_empty() {
            return Err(CrwError::ConfigError(
                "renderer.on_demand_browser.launcher.enabled = true but \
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
                "renderer.on_demand_browser.ws_url is not a valid URL: {e}"
            ))
        })?;
        let port = parsed.port().ok_or_else(|| {
            CrwError::ConfigError(
                "renderer.on_demand_browser.ws_url must include an explicit port \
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
        let windows_launch = is_windows_browser_path(&cfg.browser_path);
        let cmd_path = if windows_launch {
            cfg.cmd_path
                .clone()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(detect_cmd_path)
        } else {
            String::new()
        };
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
                close_external: cfg.close_external,
                windows_launch,
                cmd_path,
                port,
            },
            version_url,
            client,
            resolved_cache,
            transition: tokio::sync::Mutex::new(()),
            inflight: AtomicUsize::new(0),
            launched_by_us: AtomicBool::new(false),
            close_epoch: AtomicU64::new(0),
        }))
    }

    /// Ensure the browser is reachable and register one in-flight render. The
    /// returned guard must be held for the duration of the render.
    pub async fn acquire(
        self: &Arc<Self>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<OnDemandGuard> {
        let _lock = self.transition.lock().await;
        if !self.probe_ready().await {
            tracing::info!(
                browser = %self.cfg.browser_path,
                port = self.cfg.port,
                "on_demand_browser not reachable; launching"
            );
            self.launch().await?;
            self.launched_by_us.store(true, Ordering::SeqCst);
            let limit = self.cfg.startup_timeout.min(deadline.remaining());
            if limit.is_zero() {
                self.schedule_idle_close();
                return Err(CrwError::Timeout(
                    self.cfg.startup_timeout.as_millis() as u64
                ));
            }
            if let Err(e) = self.wait_ready(limit).await {
                self.schedule_idle_close();
                return Err(e);
            }
            tracing::info!(port = self.cfg.port, "on_demand_browser ready");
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
            let should_close =
                this.launched_by_us.load(Ordering::SeqCst) || this.cfg.close_external;
            if !should_close {
                return;
            }
            match this.close_browser().await {
                Ok(()) => {
                    this.launched_by_us.store(false, Ordering::SeqCst);
                    *this.resolved_cache.lock().unwrap() = None;
                    tracing::info!(port = this.cfg.port, "on_demand_browser closed after idle");
                }
                Err(e) => {
                    tracing::warn!(
                        port = this.cfg.port,
                        error = %e,
                        "on_demand_browser idle close failed"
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
        if self.cfg.windows_launch {
            let cmd_path = self.cfg.cmd_path.clone();
            let browser_path = self.cfg.browser_path.clone();
            let status = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    let mut cmd = std::process::Command::new(&cmd_path);
                    if Path::new("/mnt/c/Windows").is_dir() {
                        cmd.current_dir("/mnt/c/Windows");
                    }
                    // `start "" <browser> ...`: the empty quoted argument is the
                    // window title, so cmd treats the next argument as the
                    // program. Args are separate argv entries so interop quotes
                    // paths with spaces for Windows correctly.
                    cmd.arg("/c").arg("start").arg("").arg(&browser_path);
                    cmd.args(&args)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                }),
            )
            .await
            .map_err(|_| {
                CrwError::RendererError("on_demand_browser launch command timed out".into())
            })?
            .map_err(|e| {
                CrwError::RendererError(format!("on_demand_browser launch join error: {e}"))
            })?
            .map_err(|e| {
                CrwError::RendererError(format!(
                    "failed to run {} to launch on_demand_browser: {e}",
                    self.cfg.cmd_path
                ))
            })?;
            if !status.success() {
                return Err(CrwError::RendererError(format!(
                    "on_demand_browser launch command exited with {status}"
                )));
            }
            return Ok(());
        }
        // Native Linux launch: spawn directly and detach (drop Child). A new
        // process group keeps the browser alive if the launching shell exits.
        let mut cmd = std::process::Command::new(&self.cfg.browser_path);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| {
            CrwError::RendererError(format!(
                "failed to spawn {} for on_demand_browser: {e}",
                self.cfg.browser_path
            ))
        })?;
        let pid = child.id();
        // Reap the child when it exits (Browser.close), otherwise a long-lived
        // server accumulates zombie entries for every closed browser.
        tokio::task::spawn_blocking(move || {
            let _ = child.wait();
        });
        tracing::info!(
            pid,
            browser = %self.cfg.browser_path,
            "on_demand_browser process spawned"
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

    async fn close_browser(&self) -> CrwResult<()> {
        let resp = self
            .client
            .get(&self.version_url)
            .send()
            .await
            .map_err(|e| CrwError::RendererError(format!("on_demand_browser probe: {e}")))?;
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| CrwError::RendererError(format!("on_demand_browser probe parse: {e}")))?;
        let ws_url = body
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CrwError::RendererError(
                    "on_demand_browser /json/version has no webSocketDebuggerUrl".into(),
                )
            })?;
        let conn = CdpConnection::connect(ws_url, Duration::from_secs(5)).await?;
        // Browser.close terminates the process; the socket may drop before the
        // response frame arrives, which is success, not failure.
        let result = conn
            .send_recv(
                "Browser.close",
                serde_json::json!({}),
                None,
                Duration::from_secs(5),
            )
            .await;
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.close()).await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => {
                // The socket usually drops before the close reply arrives.
                // Give the process a moment and only fail if CDP still answers.
                tokio::time::sleep(Duration::from_millis(250)).await;
                if self.probe_ready().await {
                    Err(e)
                } else {
                    Ok(())
                }
            }
        }
    }
}

fn detect_cmd_path() -> String {
    if Path::new(DEFAULT_CMD_PATH).exists() {
        DEFAULT_CMD_PATH.to_string()
    } else {
        "cmd.exe".to_string()
    }
}

/// A Windows executable path (`C:\...`, `C:/...`, or anything containing a
/// backslash) needs `cmd.exe` on WSL; everything else is a native Linux
/// executable spawned directly.
fn is_windows_browser_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || path.contains('\\')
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
                &OnDemandBrowserLauncher {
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
    fn windows_and_linux_paths_are_classified() {
        assert!(is_windows_browser_path(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        ));
        assert!(is_windows_browser_path("D:/Edge/msedge.exe"));
        assert!(!is_windows_browser_path("/usr/bin/chromium"));
        assert!(!is_windows_browser_path("chromium"));
    }

    #[test]
    fn from_config_requires_explicit_port() {
        let cache = Arc::new(StdMutex::new(None));
        let cfg = OnDemandBrowserLauncher {
            enabled: true,
            browser_path: r"C:\Edge\msedge.exe".into(),
            ..Default::default()
        };
        assert!(OnDemandLauncher::from_config(&cfg, "ws://127.0.0.1", cache.clone()).is_err());
        assert!(OnDemandLauncher::from_config(&cfg, "ws://127.0.0.1:9222", cache).is_ok());
    }
}
