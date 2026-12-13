//! Real device (Android + iOS Simulator) + `tapwing_driver` backend
//! implementing [`FlowDriver`] for [`crate::orchestra::Orchestra`].

mod driver_detect;
mod flutter_ops;
mod hybrid;
mod launch;
mod mapping;
mod shard_outcome;
pub mod suite;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow};
use image::DynamicImage;
use serde_json::{Value, json};

pub use crate::backend::{
    AssertionError, DEFAULT_SCROLL_TIMEOUT_MS, InvalidNumericError, LOOKUP_TIMEOUT_MS, OPTIONAL_LOOKUP_TIMEOUT_MS,
    is_optional_downgradable, scroll_timeout_ms, speed_to_duration,
};
use crate::backend::{
    CallHookRequest, FlowDriver, LaunchRequest, ScrollUntilVisibleRequest, SwipeRequest, TapElementRequest,
    TapPointRequest,
};
use crate::device::{Device, Platform};
use crate::driver::Driver;
use crate::flow::ir::{ElementSelector, KeyCode, Platform as IrPlatform};
use crate::native_lane::{InputMode, NativeLaneHandle};
pub use crate::orchestra::{adjusted_timeout, is_optional, kind};

pub use hybrid::{Blackbox, IosNativeSlot, LaneStats, flows_need_ios_native};
pub use mapping::{
    IosHostKey, android_keycode, driver_selector, explain, ios_host_key, is_in_app_key, is_in_app_key_ios,
    scale_crop_bounds, screen_swipe_ratios, scroll_duration_ms,
};

use driver_detect::LaunchProbe;
use launch::{DriverKnowledge, LaunchPlan, LaunchPlanInput, decide_launch_plan, format_blackbox_demotion_warning};

/// Default `--settle-load-timeout-ms`; the driver's own default
/// (`HttpTracker.defaultSettleBound`) when the host sends nothing.
pub const DEFAULT_SETTLE_LOAD_TIMEOUT_MS: u64 = 5000;

/// Maximum `--settle-load-timeout-ms` (24 hours), preventing Dart `Duration`
/// microsecond overflow on huge values; pass `0` to remove the bound.
pub const MAX_SETTLE_LOAD_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

/// Which loads may keep settle waiting (`configure` `settleLoadTimeoutMs` /
/// `settleHttpIgnore`): CLI flags merged over `config.yaml` `tapwing:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettleLoadOpts {
    /// How long one in-flight HTTP request or pending image blocks settle, in
    /// ms; `0` removes the bound.
    pub timeout_ms: u64,
    /// Regexes (Dart syntax, unanchored, matched in the app against the full
    /// URL) for requests that never block settle.
    pub http_ignore: Vec<String>,
}

impl Default for SettleLoadOpts {
    fn default() -> Self {
        Self { timeout_ms: DEFAULT_SETTLE_LOAD_TIMEOUT_MS, http_ignore: Vec::new() }
    }
}

impl SettleLoadOpts {
    /// The CLI timeout wins over `tapwing.settleLoadTimeoutMs`; CLI ignore
    /// patterns are added to `tapwing.settleHttpIgnore`.
    pub fn resolve(
        cli_timeout_ms: Option<u64>,
        cli_http_ignore: &[String],
        config: &crate::workspace::config::TapwingConfig,
    ) -> Result<Self> {
        let timeout_ms = cli_timeout_ms.or(config.settle_load_timeout_ms).unwrap_or(DEFAULT_SETTLE_LOAD_TIMEOUT_MS);
        if timeout_ms > MAX_SETTLE_LOAD_TIMEOUT_MS {
            anyhow::bail!(
                "--settle-load-timeout-ms ({timeout_ms}) exceeds the maximum of {MAX_SETTLE_LOAD_TIMEOUT_MS} ms \
                 (24 hours); use 0 to disable the bound"
            );
        }
        let mut http_ignore = config.settle_http_ignore.clone();
        http_ignore.extend(cli_http_ignore.iter().cloned());
        Ok(Self { timeout_ms, http_ignore })
    }

    /// A driver that predates these options never confirms them and keeps
    /// waiting for every request; worth a warning only when the user changed
    /// something.
    pub fn unsupported_warning(&self, configure_result: &Value) -> Option<String> {
        (*self != Self::default() && configure_result.get("settleLoadTimeoutMs").is_none_or(Value::is_null)).then(
            || {
                "the app's tapwing_driver does not support --settle-load-timeout-ms / --settle-http-ignore \
                 (settings ignored); update the tapwing_driver package in the app"
                    .to_string()
            },
        )
    }
}

pub struct Opts {
    pub settle_policy: String,
    pub check_settle: bool,
    /// `--settle-load-timeout-ms` / `--settle-http-ignore`.
    pub settle_load: SettleLoadOpts,
    /// `-e KEY=VALUE` from the command line; wins over flow `env`.
    pub cli_env: HashMap<String, String>,
    /// Output directory for screenshots and diff artifacts (`--test-output-dir`).
    pub test_output_dir: PathBuf,
    /// Opt-in `--strict-input`: fail `inputText`/`eraseText` when no text field is focused.
    pub strict_input: bool,
    /// Optional host hint whether a soft keyboard can appear (`false` when a
    /// hardware keyboard suppresses the soft IME / simulator keyboard).
    pub soft_keyboard_hint: Option<bool>,
    /// `--maestro-compat=strict`: emulate Maestro quirks that the default mode
    /// deliberately fixes (iOS `hideKeyboard` failing on a focused field).
    pub maestro_compat_strict: bool,
    /// Shared HTTP client reused across flows for connection pooling & keep-alive.
    pub http_agent: Option<Arc<ureq::Agent>>,
    /// `--input`: which lane drives the UI (Android & iOS Simulator).
    pub input_mode: InputMode,
    /// Optional 0-based shard index (`MAESTRO_SHARD_INDEX` / `MAESTRO_SHARD_ID`).
    pub shard_index: Option<usize>,
    /// Line prefix for thread-safe console output (`""` single-shard, `"[shard N] "` sharded).
    pub log_prefix: String,
    /// F7 `--app-errors` policy, sent to the driver via `configure` `appIssues`.
    pub app_errors: crate::app_health::AppErrorsPolicy,
    /// F8b `--trace`: enables the driver's HTTP request log (`configure` `httpLog`).
    pub trace: bool,
    /// Real runs: probe the installed build for the driver while a launch starts
    /// (`--input auto` only) and keep what runs learn about it in
    /// `~/.tapwing/driver-probe.json`. Off in unit tests, which must not touch
    /// a device or the user's home.
    pub driver_probe: bool,
}

pub struct Session<'a> {
    pub dev: &'a mut Device,
    pub drv: &'a mut Driver,
    pub opts: &'a Opts,
    /// Physical screenshot pixels per driver unit, reported by the driver's
    /// `configure` (`1` on Android, the device pixel ratio on iOS, where
    /// bounds are in points).
    pub units_scale: f64,
    /// Background-warmed Android native lane (`--input auto|native`).
    pub native: Option<&'a mut NativeLaneHandle>,
    /// Lazy or background-warmed iOS Simulator native lane (`--input auto|native`).
    pub ios_native: Option<&'a mut IosNativeSlot>,
}

impl Session<'_> {
    pub fn platform(&self) -> Platform {
        self.dev.platform()
    }
}

/// Real device (Android or iOS Simulator) + in-app `tapwing_driver` backend
/// implementing [`FlowDriver`].
pub struct DeviceFlutterBackend<'a> {
    pub dev: &'a mut Device,
    pub drv: &'a mut Driver,
    pub opts: &'a Opts,
    pub units_scale: &'a mut f64,
    pub flow_app: String,
    /// Android native lane for system dialogs, WebViews, other apps and uninstrumented apps.
    pub native: Option<&'a mut NativeLaneHandle>,
    /// iOS Simulator XCTest native lane for system alerts, rotation, Home/Lock and uninstrumented apps.
    pub ios_native: Option<&'a mut IosNativeSlot>,
    pub(super) lanes: LaneStats,
    /// A system / foreign window was last in front: look at the focus again
    /// before trusting the Flutter lane.
    pub(super) native_hint: bool,
    /// Short-lived cache of the last affirmative Android `mCurrentFocus` probe,
    /// invalidated on every mutating command so consecutive read-only checks
    /// (`assertNotVisible`, etc.) avoid redundant `dumpsys` round-trips.
    focus_cache: Option<(hybrid::FocusProbe, Instant)>,
    /// iOS: an element was last found only by the native lane (a system web-auth
    /// sheet, `WKWebView`, a remote view hosted inside the app's own window),
    /// where XCTest still reports the app as foreground. Plain commands
    /// (`inputText`, `pressKey`, `hideKeyboard`, ...) then follow the native
    /// lane until a Flutter lookup succeeds again.
    pub(super) overlay_hint: bool,
    /// Android: the app of the last native `launchApp` showed nothing on
    /// screen when the launch settled, so the next required native lookup
    /// gets the bounded cold-start retry (see `native_lookup`).
    pub(super) cold_app: Option<String>,
    /// Apps marked black-box for this flow only (cleared on the next
    /// `launchApp` for that app unless promoted to sticky shard-wide black-box).
    pub(super) flow_blackbox_apps: HashSet<String>,
    /// Why the flow's last `launchApp` skipped the handshake wait without
    /// trying it (no driver in the installed build, or learned from earlier
    /// runs); `None` for a black-box fallback that waited and timed out.
    pub(super) blackbox_reason: Option<String>,
    /// What the backend knows about a step it just failed, for the step's
    /// `driver` object in the reports (see [`FlowDriver::take_failed_step_details`]).
    pub(super) failed_step_details: Option<Value>,
    /// A probe for the next launch, instead of starting one (tests).
    #[cfg(test)]
    probe_override: Option<LaunchProbe>,
    /// The result of the next host launch, instead of launching on a device (tests).
    #[cfg(test)]
    launch_override: Option<crate::device::LaunchMetrics>,
    /// The handshake deadlines to use instead of the production ones (tests).
    #[cfg(test)]
    timing_override: Option<launch::HandshakeTiming>,
    /// The cache to use instead of the user's (tests).
    #[cfg(test)]
    cache_override: Option<crate::driver_probe::cache::DriverCache>,
    /// Native-lane command count at the last [`FlowDriver::take_app_issues`]
    /// (native steps send no driver RPC, so issues are re-read after them).
    native_at_issue_take: u32,
    /// Flow start, to pick crash reports written during this flow.
    started: SystemTime,
    /// `Driver::epoch()` at the most recent intentional `stopApp`/`killApp`/`clearState`
    /// for `flow_app`, so intentional stops are never misdiagnosed as crashes.
    intentionally_stopped_epoch: Option<u64>,
    /// F8b: lane counters at the last [`FlowDriver::trace_step`].
    trace_lanes: LaneStats,
    /// F8b: whether the driver confirmed its HTTP log during this flow.
    trace_http_seen: bool,
}

impl<'a> DeviceFlutterBackend<'a> {
    pub fn new(session: &'a mut Session<'_>, flow_app: String) -> Self {
        if let Some(sim) = session.dev.as_ios() {
            sim.set_strict_clear_state(session.opts.maestro_compat_strict);
        }
        Self {
            dev: session.dev,
            drv: session.drv,
            opts: session.opts,
            units_scale: &mut session.units_scale,
            flow_app,
            native: session.native.as_deref_mut(),
            ios_native: session.ios_native.as_deref_mut(),
            lanes: LaneStats::default(),
            native_hint: false,
            focus_cache: None,
            overlay_hint: false,
            cold_app: None,
            flow_blackbox_apps: HashSet::new(),
            blackbox_reason: None,
            failed_step_details: None,
            #[cfg(test)]
            probe_override: None,
            #[cfg(test)]
            launch_override: None,
            #[cfg(test)]
            timing_override: None,
            #[cfg(test)]
            cache_override: None,
            native_at_issue_take: 0,
            started: SystemTime::now(),
            intentionally_stopped_epoch: None,
            trace_lanes: LaneStats::default(),
            trace_http_seen: false,
        }
    }

    /// The host side of `launchApp`: stop, clear, permissions and start.
    fn prepare_and_launch(&mut self, req: &LaunchRequest, host_port: u16) -> Result<crate::device::LaunchMetrics> {
        #[cfg(test)]
        if let Some(launch) = self.launch_override.take() {
            return Ok(launch);
        }
        self.dev.prepare_and_launch(
            &req.app_id,
            req.clear_state,
            req.stop_app,
            &req.permissions,
            &req.launch_arguments,
            host_port,
        )
    }

    fn mark_intentionally_stopped(&mut self, app_id: &str) {
        if app_id == self.flow_app || self.flow_app.is_empty() {
            self.intentionally_stopped_epoch = Some(self.drv.epoch());
        }
    }

    fn is_intentionally_stopped(&self) -> bool {
        self.intentionally_stopped_epoch == Some(self.drv.epoch())
    }

    /// Android: `appCrash` when the app process is gone, with the crash
    /// buffer excerpt for its last PID (Java exception or native tombstone).
    fn diagnose_android_crash(&mut self) -> Option<Value> {
        if self.is_intentionally_stopped() {
            return None;
        }
        let package = self.flow_app.clone();
        if package.is_empty() {
            return None;
        }
        let pid = self.drv.last_pid();
        let started = self.started;
        let android = self.dev.as_android()?;
        let running = |a: &crate::device::android::Android| a.pid_of(&package).ok().flatten().is_some();
        // A tombstone takes a moment to be written; poll briefly.
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            if crate::interrupt::is_interrupted() {
                return None;
            }
            // A different (relaunched) process, or the same one, is no crash
            // of the process we talked to unless its crash is in the log.
            let alive = running(android);
            let elapsed = SystemTime::now().duration_since(started).unwrap_or_default();
            let excerpt = android
                .shell("echo \"TAPWING_NOW:$(date '+%Y %m %d %H %M %S')\" && logcat -b crash -d -v threadtime")
                .ok()
                .and_then(|out| parse_android_crash_probe(&out, &package, pid, elapsed));
            if let Some(e) = excerpt {
                return Some(crate::app_health::crash_issue("App crashed", Some(&e)));
            }
            if alive {
                return None;
            }
            if Instant::now() >= deadline {
                return Some(crate::app_health::crash_issue("App process exited (no crash report in logcat)", None));
            }
            if crate::interrupt::sleep(Duration::from_millis(250)).is_err() {
                return None;
            }
        }
    }

    /// iOS Simulator: `appCrash` from the newest `.ips` report of the flow's
    /// bundle written since the flow started.
    fn diagnose_ios_crash(&self) -> Option<Value> {
        let dir = std::env::var_os("HOME").map(PathBuf::from)?.join("Library/Logs/DiagnosticReports");
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            if crate::interrupt::is_interrupted() {
                return None;
            }
            let newest = std::fs::read_dir(&dir)
                .ok()?
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "ips"))
                .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                .filter(|(m, _)| *m >= self.started)
                .filter_map(|(m, p)| {
                    let text = std::fs::read_to_string(&p).ok()?;
                    let header: Value = serde_json::from_str(text.lines().next()?).ok()?;
                    (header["bundleID"] == self.flow_app.as_str()).then_some((m, text))
                })
                .max_by_key(|(m, _)| *m);
            if let Some((_, text)) = newest {
                let excerpt = crate::app_health::ios_crash_excerpt(&text);
                return Some(crate::app_health::crash_issue("App crashed", excerpt.as_deref()));
            }
            if Instant::now() >= deadline {
                return None;
            }
            if crate::interrupt::sleep(Duration::from_millis(250)).is_err() {
                return None;
            }
        }
    }

    pub fn platform(&self) -> Platform {
        self.dev.platform()
    }

    /// Commands executed per lane so far in this flow.
    pub fn lane_stats(&self) -> LaneStats {
        self.lanes
    }

    /// Whether the app under test has no `tapwing_driver` (no handshake arrived).
    pub fn ran_blackbox(&self) -> bool {
        self.is_blackbox()
    }

    /// [`Self::ran_blackbox`] with, when the host knew before waiting, why (see
    /// [`Self::launch_without_handshake`]).
    pub fn blackbox(&self) -> Blackbox {
        let active = self.is_blackbox();
        Blackbox { active, reason: self.blackbox_reason.clone().filter(|_| active) }
    }
}

impl FlowDriver for DeviceFlutterBackend<'_> {
    fn platform(&self) -> IrPlatform {
        match self.platform() {
            Platform::Android => IrPlatform::Android,
            Platform::Ios => IrPlatform::Ios,
        }
    }

    fn set_flow_app_id(&mut self, app_id: &str) {
        self.flow_app = app_id.to_string();
        self.invalidate_focus_cache();
    }

    fn launch_app(&mut self, req: &LaunchRequest) -> Result<Value> {
        self.warn_native_unavailable();
        let platform = self.platform();
        let app_changed = !self.flow_app.is_empty() && self.flow_app != req.app_id;
        self.flow_app = req.app_id.clone();
        self.native_hint = false;
        self.invalidate_focus_cache();
        self.overlay_hint = false;
        self.cold_app = None;
        // Clear any flow-scoped black-box mark so the next `launchApp` tries
        // the fast Flutter path again unless the app missed twice in a row.
        self.clear_flow_blackbox(&req.app_id);
        self.blackbox_reason = None;
        self.failed_step_details = None;

        let was_connected = self.drv.is_connected();
        let restarting = req.stop_app || req.clear_state || app_changed || !was_connected;
        let previous_pid = self.drv.last_pid();
        if restarting {
            self.drv.disconnect();
        }
        // Reads the installed build for the driver while the app launches, so a build
        // without one need not wait for a handshake that cannot come.
        let probe = self.start_driver_probe(&req.app_id, restarting);

        // Orchestra.kt:1338-1340 (iOS keychain; Android has none).
        if req.clear_keychain
            && let Some(sim) = self.dev.as_ios()
        {
            sim.clear_keychain()?;
        }
        let host_port = self.drv.port()?;
        let launch = self.prepare_and_launch(req, host_port)?;

        let plan = decide_launch_plan(&LaunchPlanInput {
            lane_mode: self.lane_mode(),
            blackbox: self.is_blackbox_app(&req.app_id),
            native_usable: self.native_usable(),
            stop_app: req.stop_app,
            clear_state: req.clear_state,
            app_changed,
            was_connected,
            previous_pid,
            launch_pid: launch.pid,
            old_pids: &launch.old_pids,
            driver: probe.as_ref().map_or(DriverKnowledge::NotProbed, LaunchProbe::knowledge),
        });

        let start_key = match platform {
            Platform::Android => "amStartMs",
            Platform::Ios => "simctlLaunchMs",
        };

        match plan {
            LaunchPlan::Native { reason } => {
                self.drv.disconnect();
                self.finish_native_launch(&launch, reason)
            }
            LaunchPlan::SkipHandshake { reason } => self.launch_without_handshake(&launch, probe.as_ref(), reason),
            LaunchPlan::AcceptHandshake { relaunched, expected_pid, reject_pids, can_fall_back, accept_timeout } => {
                // Resolve (and cache) the iOS display name for `configure` while
                // the app is still booting, off the accept -> configure path.
                if platform == Platform::Ios {
                    let _ = self.dev.app_display_name(&req.app_id);
                }
                if relaunched {
                    self.drv.disconnect();
                }

                // In production this is `accept_timeout`; tests shorten it.
                let accept_timeout = if can_fall_back { self.handshake_timing().base } else { accept_timeout };
                let t_accept = Instant::now();
                let mut late = None;
                // While the probe still reads, the wait gives up the moment it proves there is no driver.
                let watching = probe.as_ref().filter(|_| can_fall_back);
                let accepted = self.drv.accept_with_pid_or_abort(accept_timeout, expected_pid, &reject_pids, || {
                    watching.is_some_and(|p| p.skip_reason().is_some())
                });
                let outcome = match accepted {
                    Ok(Some(o)) => o,
                    Ok(None) => {
                        let Some(reason) = watching.and_then(LaunchProbe::skip_reason) else {
                            return Err(anyhow!("the wait for the tapwing_driver handshake was aborted"));
                        };
                        return self.launch_without_handshake(&launch, probe.as_ref(), reason);
                    }
                    Err(e)
                        if can_fall_back
                            && !crate::interrupt::is_interrupted_error(&e)
                            && !crate::driver::is_protocol_mismatch(&e) =>
                    {
                        // A build the probe proved to dial is never driven black-box: it gets
                        // a longer, bounded wait, and then the step fails and says why.
                        let proven = self.wait_for_proven_driver(
                            &req.app_id,
                            &launch,
                            probe.as_ref(),
                            t_accept,
                            expected_pid,
                            &reject_pids,
                        )?;
                        let Some(connected) = proven else {
                            self.learn_missed_handshake(&req.app_id, launch.pid, probe.as_ref());
                            let demotion = self.record_handshake_miss(&req.app_id);
                            self.drv.disconnect();
                            let reason = format!("{e:#}");
                            let warning =
                                format_blackbox_demotion_warning(&self.opts.log_prefix, &req.app_id, &reason, demotion);
                            eprintln!("{warning}");
                            let why = format!(
                                "no tapwing_driver handshake ({reason}); driving the app black-box via the native lane"
                            );
                            return self.finish_native_launch(&launch, &why);
                        };
                        late = Some((connected.probe, connected.note));
                        connected.outcome
                    }
                    Err(e) => return Err(e),
                };
                let accept_ms = t_accept.elapsed().as_secs_f64() * 1000.0;

                let hs = self.launch_handshake(&req.app_id, outcome.hello["pid"].as_i64())?;
                self.record_handshake_success(&req.app_id);

                let mut res = json!({
                    "hello": outcome.hello,
                    "idle": hs.idle,
                    "pid": outcome.hello["pid"],
                    "oldPids": launch.old_pids,
                    "grantedPermissions": launch.granted_permissions,
                    "phases": {
                        "stopClearMs": launch.stop_clear_ms,
                        "permissionsMs": launch.permissions_ms,
                        start_key: launch.start_ms,
                        "acceptMs": accept_ms,
                        "rejectedConnections": outcome.rejected_connections,
                        "configureMs": hs.configure_ms,
                        "waitIdleMs": hs.wait_idle_ms,
                    }
                });
                if hs.retries > 0 {
                    res["phases"]["handshakeRetries"] = json!(hs.retries);
                }
                add_launch_warnings(&mut res, &launch);
                if let Some((probe, note)) = late {
                    res["driverProbe"] = probe;
                    res["warning"] = match res["warning"].as_str() {
                        Some(earlier) => Value::from(format!("{earlier}; {note}")),
                        None => Value::from(note),
                    };
                }
                Ok(res)
            }
            LaunchPlan::ReuseConnection => {
                if platform == Platform::Ios {
                    let _ = self.dev.app_display_name(&req.app_id);
                }
                let t_idle = Instant::now();
                let idle = self.drv.call("waitIdle", json!({ "timeoutMs": 5000 }))?;
                let wait_idle_ms = t_idle.elapsed().as_secs_f64() * 1000.0;
                self.record_handshake_success(&req.app_id);
                let mut res = json!({
                    "idle": idle,
                    "pid": launch.pid,
                    "grantedPermissions": launch.granted_permissions,
                    "phases": {
                        "stopClearMs": launch.stop_clear_ms,
                        "permissionsMs": launch.permissions_ms,
                        start_key: launch.start_ms,
                        "acceptMs": 0.0,
                        "rejectedConnections": 0,
                        "configureMs": 0.0,
                        "waitIdleMs": wait_idle_ms,
                    }
                });
                add_launch_warnings(&mut res, &launch);
                Ok(res)
            }
        }
    }

    fn stop_app(&mut self, app_id: &str) -> Result<Value> {
        self.cold_app = None;
        self.invalidate_focus_cache();
        self.dev.stop_app(app_id)?;
        self.mark_intentionally_stopped(app_id);
        self.drv.disconnect();
        Ok(Value::Null)
    }

    fn kill_app(&mut self, app_id: &str) -> Result<Value> {
        self.cold_app = None;
        self.invalidate_focus_cache();
        self.dev.kill_app(app_id)?;
        self.mark_intentionally_stopped(app_id);
        self.drv.disconnect();
        Ok(Value::Null)
    }

    fn clear_state(&mut self, app_id: &str) -> Result<Value> {
        self.cold_app = None;
        self.invalidate_focus_cache();
        self.dev.clear_state(app_id)?;
        self.mark_intentionally_stopped(app_id);
        self.drv.disconnect();
        Ok(Value::Null)
    }

    fn clear_keychain(&mut self) -> Result<Value> {
        if let Some(sim) = self.dev.as_ios() {
            sim.clear_keychain()?;
        }
        // iOS-only; no-op on Android matching Maestro (`AndroidDriver.kt`).
        Ok(Value::Null)
    }

    fn set_permissions(&mut self, app_id: &str, permissions: &BTreeMap<String, String>) -> Result<Value> {
        self.invalidate_focus_cache();
        if let Some(sim) = self.dev.as_ios() {
            let (applied, unsupported) = sim.set_permissions(app_id, permissions)?;
            if applied > 0 {
                // Permission changes may terminate the running app; reattach
                // (or fail clearly) on the next driver command.
                self.drv.disconnect();
            }
            let mut res = json!({ "privacyActions": applied });
            add_unsupported_permissions_warning(&mut res, &unsupported);
            return Ok(res);
        }
        let android = self.dev.as_android().ok_or_else(|| anyhow!("setPermissions: no device"))?;
        let outcome = android.set_permissions(app_id, permissions)?;
        if outcome.revoked > 0 {
            // Android kills an app whose runtime permission is revoked; its
            // driver connection is dead, so the next command reattaches (or
            // fails clearly) instead of talking to a stale socket.
            self.drv.disconnect();
        }
        Ok(json!({ "permissionOps": outcome.applied, "revoked": outcome.revoked }))
    }

    fn tap_on_element(&mut self, req: &TapElementRequest) -> Result<Value> {
        let res = self.route_selector_opt(
            req.timeout_ms,
            false,
            req.optional,
            |s, t| s.flutter_tap_on_element(&TapElementRequest { timeout_ms: t, ..req.clone() }),
            |ops, t| ops.tap_on_element(&TapElementRequest { timeout_ms: t, ..req.clone() }),
        );
        self.invalidate_focus_cache();
        res
    }

    fn tap_on_point(&mut self, req: &TapPointRequest) -> Result<Value> {
        let res = self.route_plain(false, |s| s.flutter_tap_on_point(req), |ops| ops.tap_on_point(req));
        self.invalidate_focus_cache();
        res
    }

    fn assert_visible(&mut self, selector: &ElementSelector, timeout_ms: u64, optional: bool) -> Result<Value> {
        self.route_selector_opt(
            timeout_ms,
            false,
            optional,
            |s, t| s.flutter_assert_visible(selector, t, optional),
            |ops, t| ops.assert_visible(selector, t),
        )
    }

    fn assert_not_visible(&mut self, selector: &ElementSelector, timeout_ms: u64, optional: bool) -> Result<Value> {
        // A system dialog on top leaves the (paused) Flutter tree answering
        // "not visible", so the window owner is checked before trusting it.
        self.route_selector(
            timeout_ms,
            true,
            |s, t| s.flutter_assert_not_visible(selector, t, optional),
            |ops, t| ops.assert_not_visible(selector, t),
        )
    }

    fn find_element_bounds(&mut self, selector: &ElementSelector, timeout_ms: u64, optional: bool) -> Result<[i64; 4]> {
        self.route_selector_opt(
            timeout_ms,
            false,
            optional,
            |s, t| s.flutter_find_element_bounds(selector, t, optional),
            |ops, t| ops.find_element_bounds(selector, t),
        )
    }

    fn input_text(&mut self, text: &str) -> Result<Value> {
        let res = self.route_plain(false, |s| s.flutter_input_text(text), |ops| ops.input_text(text));
        self.invalidate_focus_cache();
        res
    }

    fn erase_text(&mut self, characters: i32) -> Result<Value> {
        let res = self.route_plain(false, |s| s.flutter_erase_text(characters), |ops| ops.erase_text(characters));
        self.invalidate_focus_cache();
        res
    }

    fn copy_text_from(
        &mut self,
        selector: &ElementSelector,
        timeout_ms: u64,
        optional: bool,
    ) -> Result<(String, Value)> {
        self.route_selector_opt(
            timeout_ms,
            false,
            optional,
            |s, t| s.flutter_copy_text_from(selector, t, optional),
            |ops, t| ops.copy_text_from(selector, t),
        )
    }

    fn back_press(&mut self) -> Result<Value> {
        // Back must reach the window that owns the screen (a permission
        // dialog is not part of the Flutter navigator), so always look.
        let res = self.route_plain(true, |s| s.flutter_back_press(), |ops| ops.back_press());
        self.invalidate_focus_cache();
        res
    }

    fn hide_keyboard(&mut self) -> Result<Value> {
        let strict = self.opts.maestro_compat_strict;
        let res = self.route_plain(false, |s| s.flutter_hide_keyboard(), |ops| ops.hide_keyboard(strict));
        self.invalidate_focus_cache();
        res
    }

    fn press_key(&mut self, code: KeyCode) -> Result<Value> {
        // Dispatch BEFORE setting `native_hint = true` for `KeyCode::Home`:
        // otherwise `keys_use_host()` -> `decide(false)` probes focus while the
        // Flutter app is still in front and resets `native_hint` back to `false`.
        let res = if self.keys_use_host() { self.host_press_key(code) } else { self.flutter_press_key(code) };
        self.invalidate_focus_cache();
        let res = res?;
        if code == KeyCode::Home {
            self.native_hint = true;
            self.cold_app = None;
        }
        Ok(res)
    }

    fn scroll(&mut self) -> Result<Value> {
        let res = self.route_plain(false, |s| s.flutter_scroll(), |ops| ops.scroll());
        self.invalidate_focus_cache();
        res
    }

    fn swipe(&mut self, req: &SwipeRequest) -> Result<Value> {
        let res = if req.element_selector.is_some() && req.direction.is_some() {
            self.route_selector(
                req.timeout_ms,
                false,
                |s, t| s.flutter_swipe(&SwipeRequest { timeout_ms: t, ..req.clone() }),
                |ops, t| ops.swipe(&SwipeRequest { timeout_ms: t, ..req.clone() }),
            )
        } else {
            self.route_plain(false, |s| s.flutter_swipe(req), |ops| ops.swipe(req))
        };
        self.invalidate_focus_cache();
        res
    }

    fn scroll_until_visible(&mut self, req: &ScrollUntilVisibleRequest) -> Result<Value> {
        // Check focus before starting a scroll loop so scrolling works in
        // browsers, Settings, and other external apps in `auto` mode.
        let res = self.route_plain(true, |s| s.flutter_scroll_until_visible(req), |ops| ops.scroll_until_visible(req));
        self.invalidate_focus_cache();
        res
    }

    fn wait_for_animation_to_end(&mut self, timeout_ms: Option<u64>) -> Result<Value> {
        self.route_plain(
            false,
            |s| s.flutter_wait_for_animation_to_end(timeout_ms),
            |ops| ops.wait_for_animation_to_end(timeout_ms),
        )
    }

    fn screenshot_bytes(&mut self) -> Result<Vec<u8>> {
        self.dev.screenshot_bytes()
    }

    fn screenshot_image(&mut self) -> Result<DynamicImage> {
        self.dev.screenshot_image()
    }

    fn open_link(&mut self, link: &str, app_id: Option<&str>, auto_verify: bool, browser: bool) -> Result<Value> {
        // Another app is in front now: a launch's cold-start retry must not carry over to it.
        self.cold_app = None;
        self.invalidate_focus_cache();
        if let Some(sim) = self.dev.as_ios() {
            sim.open_url(link)?;
            if self.ios_native.as_deref().is_some_and(IosNativeSlot::is_started) {
                self.native_hint = true;
            }
            return Ok(self.settle_if_connected());
        }
        let android = self.dev.as_android().ok_or_else(|| anyhow!("openLink: no device"))?;
        let warning = android.open_link(link, app_id, auto_verify, browser)?;
        // Opening a link can switch focus to a browser, chooser, or another app.
        self.native_hint = true;
        let mut res = match self.settle_if_connected() {
            Value::Null => json!({}),
            idle => json!({ "idle": idle }),
        };
        if let Some(w) = warning {
            res["warning"] = Value::from(w);
        }
        Ok(res)
    }

    fn set_location(&mut self, latitude: f64, longitude: f64) -> Result<Value> {
        if let Some(sim) = self.dev.as_ios() {
            sim.set_location(latitude, longitude)?;
            return Ok(json!({ "latitude": latitude, "longitude": longitude }));
        }
        let is_emu = self.dev.as_android().is_some_and(|a| crate::device::android::is_emulator(&a.serial));
        if is_emu {
            self.dev
                .as_android()
                .ok_or_else(|| anyhow!("setLocation: no device"))?
                .set_location(latitude, longitude)?;
            return Ok(json!({ "latitude": latitude, "longitude": longitude }));
        }
        if self.native_usable() {
            self.run_android_native(|ops| ops.set_location(latitude, longitude))?;
            return Ok(json!({ "latitude": latitude, "longitude": longitude, "lane": "native" }));
        }
        self.dev.as_android().ok_or_else(|| anyhow!("setLocation: no device"))?.set_location(latitude, longitude)?;
        Ok(json!({ "latitude": latitude, "longitude": longitude }))
    }

    fn set_orientation(&mut self, orientation: &str) -> Result<Value> {
        self.invalidate_focus_cache();
        if self.platform() == Platform::Ios {
            if self.lane_mode() != InputMode::Flutter && self.native_usable() {
                let res = self.run_ios_native(|ops| ops.set_orientation(orientation))?;
                let _ = self.settle_if_connected();
                return Ok(res);
            }
            self.dev.as_ios().ok_or_else(|| anyhow!("setOrientation: no device"))?.set_orientation(orientation)?;
        } else {
            self.dev.as_android().ok_or_else(|| anyhow!("setOrientation: no device"))?.set_orientation(orientation)?;
            if let Some(client) = self.native.as_deref_mut().and_then(NativeLaneHandle::try_get) {
                client.invalidate_screen();
            }
        }
        // `Maestro.setOrientation` waits for the app to settle after rotating.
        Ok(self.settle_if_connected())
    }

    fn add_media(&mut self, media_paths: &[String]) -> Result<Value> {
        if let Some(sim) = self.dev.as_ios() {
            sim.add_media(media_paths)?;
            return Ok(json!({ "files": media_paths.len() }));
        }
        let android = self.dev.as_android().ok_or_else(|| anyhow!("addMedia: no device"))?;
        let remote = android.add_media(media_paths)?;
        Ok(json!({ "files": remote.len(), "devicePaths": remote }))
    }

    fn start_recording(&mut self, out_path: &Path) -> Result<Value> {
        let started = if let Some(sim) = self.dev.as_ios() {
            sim.start_recording(out_path)?
        } else {
            self.dev.as_android().ok_or_else(|| anyhow!("startRecording: no device"))?.start_recording(out_path)?
        };
        Ok(json!({ "path": out_path, "alreadyRecording": !started }))
    }

    fn stop_recording(&mut self) -> Result<Value> {
        let path = if let Some(sim) = self.dev.as_ios() {
            sim.stop_recording()?
        } else {
            self.dev.as_android().ok_or_else(|| anyhow!("stopRecording: no device"))?.stop_recording()?
        };
        Ok(json!({ "path": path }))
    }

    fn is_airplane_mode_enabled(&mut self) -> Result<bool> {
        match self.dev.as_android() {
            Some(android) => android.is_airplane_mode_enabled(),
            // Airplane mode does not exist on iOS simulators (Maestro parity).
            None => Ok(false),
        }
    }

    fn set_airplane_mode(&mut self, enabled: bool) -> Result<Value> {
        if self.platform() == Platform::Ios {
            return Ok(json!({
                "noop": true,
                "warning": "Airplane mode is not available on iOS simulators (Maestro parity: ignored)",
            }));
        }
        let android = self.dev.as_android().ok_or_else(|| anyhow!("setAirplaneMode: no device"))?;
        android.set_airplane_mode(enabled)?;
        Ok(json!({ "enabled": enabled }))
    }

    fn is_dark_mode_enabled(&mut self) -> Result<bool> {
        self.dev.is_dark_mode()
    }

    fn set_dark_mode(&mut self, enabled: bool) -> Result<Value> {
        self.invalidate_focus_cache();
        if let Some(sim) = self.dev.as_ios() {
            sim.set_dark_mode(enabled)?;
            return Ok(self.settle_if_connected());
        }
        let android = self.dev.as_android().ok_or_else(|| anyhow!("setDarkMode: no device"))?;
        android.set_dark_mode(enabled)?;
        // Dark mode recreates the activity; let the app settle (`AndroidDriver` callers wait too).
        Ok(self.settle_if_connected())
    }

    fn check_busy_after(&mut self) -> Option<Value> {
        if self.drv.is_connected() { self.drv.call("busy", json!({})).ok() } else { None }
    }

    fn call_hook(&mut self, req: &CallHookRequest) -> Result<Value> {
        if self.lane_mode() == InputMode::Native {
            anyhow::bail!("callHook requires Flutter tapwing_driver and cannot run with `--input native`");
        }
        self.invalidate_focus_cache();
        self.lanes.flutter += 1;
        self.flutter_call_hook(req)
    }

    fn warm_attach(&mut self, app_id: &str) -> Result<Value> {
        self.flutter_warm_attach(app_id)
    }

    fn take_app_issues(&mut self) -> crate::app_health::IssueBatch {
        if !self.opts.app_errors.enabled() {
            return crate::app_health::IssueBatch::default();
        }
        if self.lanes.native != self.native_at_issue_take {
            self.native_at_issue_take = self.lanes.native;
            // Skip probing the Flutter isolate while an external window owns
            // focus (`native_hint`): the app may be OS-suspended, and issues
            // stay buffered in Dart by `max_seq` until the next Flutter RPC.
            if !self.native_hint {
                self.drv.poll_issues();
            }
        }
        self.drv.take_issue_batch()
    }

    fn drain_app_issues(&mut self) -> crate::app_health::IssueBatch {
        if !self.opts.app_errors.enabled() {
            return crate::app_health::IssueBatch::default();
        }
        if !self.native_hint {
            self.drv.poll_issues();
        }
        self.drv.take_issue_batch()
    }

    fn trace_step(&mut self) -> crate::trace::TraceBatch {
        if !self.opts.trace {
            return crate::trace::TraceBatch::default();
        }
        let (now, before) = (self.lanes, self.trace_lanes);
        self.trace_lanes = now;
        let (flutter, native) = (now.flutter > before.flutter, now.native > before.native);
        self.trace_http_seen |= self.drv.http_log_enabled();
        // Native-lane steps send no driver RPC: re-read what finished meanwhile,
        // unless an external window owns focus (`native_hint`) and the app may
        // be OS-suspended.
        if native && !self.native_hint {
            self.drv.poll_http();
        }
        let mut batch = self.drv.take_http_batch();
        batch.lane = Some(match (flutter, native) {
            (true, true) => "hybrid",
            (true, false) => "flutter",
            (false, true) => "native",
            (false, false) => "host",
        });
        batch
    }

    fn trace_drain(&mut self) -> crate::trace::TraceBatch {
        if !self.opts.trace {
            return crate::trace::TraceBatch::default();
        }
        self.trace_http_seen |= self.drv.http_log_enabled();
        let in_flight = if !self.native_hint { self.drv.poll_http() } else { Vec::new() };
        let mut batch = self.drv.take_http_batch();
        batch.in_flight = in_flight;
        batch
    }

    fn trace_http_status(&self) -> &'static str {
        match (self.opts.trace, self.trace_http_seen || self.drv.http_log_enabled()) {
            (false, _) => "off",
            (true, true) => "enabled",
            (true, false) => "unsupported",
        }
    }

    fn diagnose_crash(&mut self) -> Option<Value> {
        // Only after the connection to the app dropped (and never after an
        // intentional stopApp / killApp / clearState): a failed assertion on
        // a live app is not a crash.
        if !self.opts.app_errors.enabled()
            || self.is_blackbox()
            || self.drv.is_connected()
            || self.is_intentionally_stopped()
        {
            return None;
        }
        match self.platform() {
            Platform::Android => self.diagnose_android_crash(),
            Platform::Ios => self.diagnose_ios_crash(),
        }
    }

    fn capture_failure_hierarchy(&mut self) -> Option<(String, crate::ui_tree::TreeNode)> {
        self.capture_failure_hierarchy_impl()
    }

    fn take_failed_step_details(&mut self) -> Option<Value> {
        self.failed_step_details.take()
    }
}

/// Session-level driver settings. Always sent on attach because an app
/// outliving an earlier session retains its old settings.
pub fn driver_config(opts: &Opts, platform: Platform, app_name: Option<&str>) -> Value {
    let mut cfg = json!({
        "settlePolicy": opts.settle_policy,
        "strictInput": opts.strict_input,
        "platform": platform.wire_name(),
        "strictHideKeyboard": opts.maestro_compat_strict && platform == Platform::Ios,
        // `""` clears a name left over from an earlier session.
        "appName": app_name.unwrap_or(""),
    });
    if let Some(sk) = opts.soft_keyboard_hint {
        cfg["softKeyboard"] = Value::from(sk);
    }
    // F7: explicit either way, so `off` also uninstalls hooks left over from
    // an earlier session with the same app process.
    cfg["appIssues"] = Value::Bool(opts.app_errors.enabled());
    // F8b: explicit either way, so a run without `--trace` also stops a log
    // left enabled by an earlier traced session in the same app process.
    cfg["httpLog"] = Value::Bool(opts.trace);
    // Explicit either way, for the same reason; older drivers ignore both.
    cfg["settleLoadTimeoutMs"] = Value::from(opts.settle_load.timeout_ms);
    cfg["settleHttpIgnore"] = json!(opts.settle_load.http_ignore);
    cfg
}

/// Puts what a launch could not do as asked into its result, so the report
/// carries it and not only stderr: permissions the platform cannot set, and a
/// `clearState` that fell back to reinstalling the app.
pub(super) fn add_launch_warnings(res: &mut Value, launch: &crate::device::LaunchMetrics) {
    add_unsupported_permissions_warning(res, &launch.unsupported_permissions);
    if let Some(fallback) = &launch.clear_state_fallback {
        // The stderr line starts with `warning: `; the report field is one already.
        let fallback = fallback.strip_prefix("warning: ").unwrap_or(fallback);
        res["clearStateFallback"] = Value::from(fallback);
        res["warning"] = match res["warning"].as_str() {
            Some(earlier) => Value::from(format!("{earlier}; {fallback}")),
            None => Value::from(fallback),
        };
    }
}

pub(super) fn add_unsupported_permissions_warning(res: &mut Value, unsupported: &[String]) {
    if !unsupported.is_empty() {
        res["unsupportedPermissions"] = json!(unsupported);
        res["warning"] = Value::from(format!(
            "permissions not settable on the iOS simulator via simctl (ignored): {}",
            unsupported.join(", ")
        ));
    }
}

/// Parses the `TAPWING_NOW:` device clock header + `logcat -b crash -d -v threadtime`
/// output and filters crashes to those occurring at or after `elapsed` before now.
fn parse_android_crash_probe(output: &str, package: &str, pid: Option<i64>, elapsed: Duration) -> Option<String> {
    let mut clock = None;
    let mut log = output;
    if let Some((first, rest)) = output.split_once('\n')
        && let Some(raw_dt) = first.trim().strip_prefix("TAPWING_NOW:")
    {
        clock = crate::app_health::parse_device_datetime(raw_dt);
        log = rest;
    } else if let Some(raw_dt) = output.trim().strip_prefix("TAPWING_NOW:") {
        clock = crate::app_health::parse_device_datetime(raw_dt);
        log = "";
    }
    let elapsed_ms = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
    let since = clock.map(|c| (c.epoch_ms.saturating_sub(elapsed_ms), c));
    crate::app_health::android_crash_excerpt(log, package, pid, since)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clear_state_fallback_reaches_the_launch_result_next_to_other_warnings() {
        let launch = |unsupported: &[&str], fallback: Option<&str>| crate::device::LaunchMetrics {
            stop_clear_ms: 0,
            permissions_ms: 0,
            start_ms: 0,
            granted_permissions: 0,
            pid: Some(1),
            old_pids: vec![],
            unsupported_permissions: unsupported.iter().map(|s| s.to_string()).collect(),
            clear_state_fallback: fallback.map(str::to_string),
        };
        let fallback = "warning: clearState dev.example.app: could not empty the data container (denied); \
                        reinstalling the app instead";

        // Nothing to say: the result is left alone.
        let mut res = json!({});
        add_launch_warnings(&mut res, &launch(&[], None));
        assert_eq!(res, json!({}));

        // The fallback alone, without the stderr prefix.
        let mut res = json!({});
        add_launch_warnings(&mut res, &launch(&[], Some(fallback)));
        let text = res["warning"].as_str().unwrap();
        assert!(text.starts_with("clearState dev.example.app: could not empty"), "{text}");
        assert_eq!(res["clearStateFallback"], res["warning"]);

        // With unsupported permissions both are kept.
        let mut res = json!({});
        add_launch_warnings(&mut res, &launch(&["notifications"], Some(fallback)));
        let text = res["warning"].as_str().unwrap();
        assert!(text.contains("notifications") && text.contains("reinstalling the app instead"), "{text}");
        assert_eq!(res["unsupportedPermissions"], json!(["notifications"]));
    }

    #[test]
    fn android_crash_probe_rejects_old_crashes_and_allows_recent_ones() {
        let log = "\
TAPWING_NOW:2026 11 25 13 15 00
--------- beginning of crash
11-25 13:10:00.000  1111  1111 E AndroidRuntime: FATAL EXCEPTION: main
11-25 13:10:00.000  1111  1111 E AndroidRuntime: Process: dev.tapwing.app, PID: 1111
11-25 13:10:00.000  1111  1111 E AndroidRuntime: java.lang.RuntimeException: old crash
";
        // Flow started 5 s ago (13:14:55): 13:10:00 crash is rejected whether PID is None or Some(1111).
        assert!(parse_android_crash_probe(log, "dev.tapwing.app", None, Duration::from_secs(5)).is_none());
        assert!(parse_android_crash_probe(log, "dev.tapwing.app", Some(1111), Duration::from_secs(5)).is_none());

        let with_new = format!(
            "{log}11-25 13:14:58.250  2222  2222 E AndroidRuntime: FATAL EXCEPTION: main\n\
             11-25 13:14:58.250  2222  2222 E AndroidRuntime: Process: dev.tapwing.app, PID: 2222\n\
             11-25 13:14:58.250  2222  2222 E AndroidRuntime: java.lang.IllegalStateException: new crash\n"
        );
        let excerpt = parse_android_crash_probe(&with_new, "dev.tapwing.app", None, Duration::from_secs(5)).unwrap();
        assert!(excerpt.contains("new crash"), "{excerpt}");
        assert!(!excerpt.contains("old crash"), "{excerpt}");

        // With known PID 2222, matches new crash; with stale PID 1111, rejects.
        assert!(parse_android_crash_probe(&with_new, "dev.tapwing.app", Some(2222), Duration::from_secs(5)).is_some());
        assert!(parse_android_crash_probe(&with_new, "dev.tapwing.app", Some(1111), Duration::from_secs(5)).is_none());
    }

    #[test]
    fn android_crash_probe_without_clock_requires_known_pid() {
        let log = "\
11-25 13:10:00.000  1111  1111 E AndroidRuntime: FATAL EXCEPTION: main
11-25 13:10:00.000  1111  1111 E AndroidRuntime: Process: dev.tapwing.app, PID: 1111
";
        assert!(parse_android_crash_probe(log, "dev.tapwing.app", None, Duration::from_secs(5)).is_none());
        assert!(parse_android_crash_probe(log, "dev.tapwing.app", Some(1111), Duration::from_secs(5)).is_some());
    }

    #[test]
    fn backgrounded_native_hint_skips_poll_issues_and_poll_http_without_dropping_connection() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;

        // Peer sends hello, then simulates an OS-suspended backgrounded app:
        // stays completely silent until the host disconnects.
        let mut drv = Driver::listen(0).unwrap();
        let port = drv.port().unwrap();
        let peer = std::thread::spawn(move || {
            let mut app = TcpStream::connect(("127.0.0.1", port)).unwrap();
            writeln!(app, r#"{{"event":"hello","params":{{"protocol":1,"pid":88}}}}"#).unwrap();
            let _ = BufReader::new(app).read_line(&mut String::new());
        });
        drv.accept(Duration::from_secs(2)).unwrap();
        drv.set_http_log(true);
        // Keep the production 10 s silence timeout so any unguarded poll stalls 10 s.
        drv.set_silence_timeout(Duration::from_secs(10));

        let mut dev = Device::Android(crate::device::Android::new("unreachable".into()));
        let opts = Opts {
            settle_policy: "v2".into(),
            check_settle: false,
            settle_load: Default::default(),
            cli_env: HashMap::new(),
            test_output_dir: PathBuf::from("out"),
            strict_input: false,
            soft_keyboard_hint: None,
            maestro_compat_strict: false,
            http_agent: None,
            input_mode: InputMode::Auto,
            shard_index: None,
            log_prefix: String::new(),
            app_errors: crate::app_health::AppErrorsPolicy::Report,
            trace: true,
            driver_probe: false,
        };
        let mut session =
            Session { dev: &mut dev, drv: &mut drv, opts: &opts, units_scale: 1.0, native: None, ios_native: None };
        let mut backend = DeviceFlutterBackend::new(&mut session, "com.example.app".into());
        backend.native_hint = true;
        backend.lanes.native = 1;

        let t0 = Instant::now();
        let step_issues = backend.take_app_issues();
        let step_trace = backend.trace_step();
        let end_issues = backend.drain_app_issues();
        let end_trace = backend.trace_drain();
        let elapsed = t0.elapsed();

        assert!(elapsed < Duration::from_millis(200), "polls stalled on backgrounded peer: {elapsed:?}");
        assert!(backend.drv.is_connected(), "skipping background polls must preserve the driver socket");
        assert!(step_issues.current.is_empty() && end_issues.current.is_empty());
        assert_eq!(step_trace.lane, Some("native"));
        assert!(end_trace.in_flight.is_empty());

        drop(backend);
        drop(drv);
        peer.join().unwrap();
    }
}
