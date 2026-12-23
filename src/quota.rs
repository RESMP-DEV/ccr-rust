// SPDX-License-Identifier: AGPL-3.0-or-later

//! Headroom snapshot tracker and background poller for quota-gated tier
//! selection (e.g. MiniMax Token Plan reserve floor).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use tokio::io::AsyncReadExt;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{Config, QuotaSourceConfig, QuotaSourceKind};

/// Rolling telemetry window retained per quota source.
const TELEMETRY_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Hard cap on retained samples per source.
const TELEMETRY_MAX_SAMPLES: usize = 60;

/// Derived rolling telemetry for one quota source.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSourceTelemetry {
    pub source: String,
    /// Positive value means remaining percentage is dropping per hour.
    pub burn_rate_pct_per_hour: f64,
    /// Positive urgency signal derived from the burn rate.
    pub urgency_pct_per_hour: f64,
    pub sample_count: usize,
    pub interval_remaining_pct: Option<f64>,
    pub weekly_remaining_pct: Option<f64>,
    pub interval_remains_ms: Option<u64>,
    pub weekly_remains_ms: Option<u64>,
    pub captured_at: Option<Instant>,
    pub window_duration: Duration,
}

#[derive(Debug, Clone, Copy)]
struct QuotaSample {
    at: Instant,
    interval_remaining_pct: f64,
}

/// Point-in-time headroom percentages and rollover countdowns captured from a
/// quota source.
#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub interval_remaining_pct: Option<f64>,
    pub weekly_remaining_pct: Option<f64>,
    pub interval_remains_ms: Option<u64>,
    pub weekly_remains_ms: Option<u64>,
    pub captured_at: Instant,
}

impl QuotaSnapshot {
    pub fn new(interval_remaining_pct: Option<f64>, weekly_remaining_pct: Option<f64>) -> Self {
        Self {
            interval_remaining_pct,
            weekly_remaining_pct,
            interval_remains_ms: None,
            weekly_remains_ms: None,
            captured_at: Instant::now(),
        }
    }

    pub fn effective_interval_remains_ms(&self) -> Option<u64> {
        self.interval_remains_ms.map(|ms| {
            ms.saturating_sub(self.captured_at.elapsed().as_millis().min(u64::MAX as u128) as u64)
        })
    }

    pub fn effective_weekly_remains_ms(&self) -> Option<u64> {
        self.weekly_remains_ms.map(|ms| {
            ms.saturating_sub(self.captured_at.elapsed().as_millis().min(u64::MAX as u128) as u64)
        })
    }
}

/// Thread-safe cache of latest quota snapshots per named source.
#[derive(Debug, Default)]
pub struct QuotaTracker {
    snapshots: RwLock<HashMap<String, QuotaSnapshot>>,
    samples: RwLock<HashMap<String, Vec<QuotaSample>>>,
}

impl QuotaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&self, source: &str, snapshot: QuotaSnapshot) {
        self.record_telemetry_sample(
            source,
            snapshot.interval_remaining_pct,
            snapshot.captured_at,
        );
        self.snapshots.write().insert(source.to_string(), snapshot);
    }

    fn record_telemetry_sample(&self, source: &str, pct: Option<f64>, at: Instant) {
        let Some(pct) = pct.filter(|value| value.is_finite()) else {
            return;
        };
        let mut samples = self.samples.write();
        let entry = samples.entry(source.to_string()).or_default();
        // A rollover replenishes the remaining percentage. Discard the pre-
        // rollover baseline so the slope can never turn negative or blend two
        // unrelated quota intervals.
        if entry
            .last()
            .is_some_and(|last| pct > last.interval_remaining_pct + f64::EPSILON)
        {
            entry.clear();
        }
        entry.push(QuotaSample {
            at,
            interval_remaining_pct: pct.clamp(0.0, 100.0),
        });
        prune_samples(entry, at);
    }

    /// Rolling telemetry for `source`, or `None` when no usable samples exist.
    pub fn telemetry(&self, source: &str) -> Option<QuotaSourceTelemetry> {
        self.telemetry_at(source, Instant::now())
    }

    /// Alias for [`QuotaTracker::telemetry`] for callers that prefer the
    /// source-oriented name.
    pub fn source_telemetry(&self, source: &str) -> Option<QuotaSourceTelemetry> {
        self.telemetry(source)
    }

    /// Current positive burn rate for `source`, when enough samples exist.
    pub fn burn_rate_pct_per_hour(&self, source: &str) -> Option<f64> {
        self.telemetry(source)
            .map(|telemetry| telemetry.burn_rate_pct_per_hour)
    }

    /// Current positive urgency rate for `source`, when enough samples exist.
    pub fn urgency_pct_per_hour(&self, source: &str) -> Option<f64> {
        self.telemetry(source)
            .map(|telemetry| telemetry.urgency_pct_per_hour)
    }

    /// Number of samples currently retained for `source`.
    pub fn sample_count(&self, source: &str) -> usize {
        self.telemetry(source)
            .map(|telemetry| telemetry.sample_count)
            .unwrap_or(0)
    }

    fn telemetry_at(&self, source: &str, now: Instant) -> Option<QuotaSourceTelemetry> {
        let samples = self.samples.read();
        let entry = samples.get(source)?;
        let cutoff = now.checked_sub(TELEMETRY_WINDOW)?;
        let retained: Vec<QuotaSample> = entry
            .iter()
            .copied()
            .filter(|sample| sample.at >= cutoff && sample.at <= now)
            .collect();
        if retained.is_empty() {
            return None;
        }
        let (first, last) = (retained[0], retained[retained.len() - 1]);
        let elapsed_hours = last
            .at
            .checked_duration_since(first.at)
            .map(|duration| duration.as_secs_f64() / 3600.0)
            .unwrap_or(0.0);
        let burn_rate = if elapsed_hours > 0.0 {
            ((first.interval_remaining_pct - last.interval_remaining_pct) / elapsed_hours).max(0.0)
        } else {
            0.0
        };
        let snapshot = self.snapshots.read().get(source).cloned();
        Some(QuotaSourceTelemetry {
            source: source.to_string(),
            burn_rate_pct_per_hour: burn_rate,
            urgency_pct_per_hour: burn_rate,
            sample_count: retained.len(),
            interval_remaining_pct: snapshot
                .as_ref()
                .and_then(|snap| snap.interval_remaining_pct),
            weekly_remaining_pct: snapshot.as_ref().and_then(|snap| snap.weekly_remaining_pct),
            interval_remains_ms: snapshot.as_ref().and_then(|snap| snap.interval_remains_ms),
            weekly_remains_ms: snapshot.as_ref().and_then(|snap| snap.weekly_remains_ms),
            captured_at: snapshot.as_ref().map(|snap| snap.captured_at),
            window_duration: TELEMETRY_WINDOW,
        })
    }

    /// Return the snapshot for `source` only if present and fresher than
    /// `stale_after`. Absent or expired snapshots return `None` so callers
    /// fail open rather than blocking traffic on stale telemetry.
    pub fn snapshot_if_fresh(&self, source: &str, stale_after: Duration) -> Option<QuotaSnapshot> {
        let guard = self.snapshots.read();
        guard
            .get(source)
            .filter(|snap| snap.captured_at.elapsed() <= stale_after)
            .cloned()
    }

    /// Prune any cached snapshots whose source name is not in `active`.
    pub fn retain_sources(&self, active: &HashSet<&str>) {
        self.snapshots
            .write()
            .retain(|source, _| active.contains(source.as_str()));
        self.samples
            .write()
            .retain(|source, _| active.contains(source.as_str()));
    }

    /// Parse a MiniMax `remains_percent` JSON payload or a `file_snapshot` JSON
    /// payload into a [`QuotaSnapshot`].
    pub fn parse_minimax_remains_percent(body: &serde_json::Value) -> Option<QuotaSnapshot> {
        if let Some(status_code) = body
            .get("base_resp")
            .and_then(|resp| resp.get("status_code"))
            .and_then(serde_json::Value::as_i64)
        {
            if status_code != 0 {
                return None;
            }
        }

        let model_remains = body
            .get("model_remains")
            .or_else(|| body.get("data").and_then(|data| data.get("model_remains")));

        let (
            (interval_remaining_pct, weekly_remaining_pct),
            (interval_remains_ms, weekly_remains_ms),
        ) = if let Some(entries) = model_remains.and_then(serde_json::Value::as_array) {
            // Live MiniMax `remains_percent` returns separate `general`
            // (shared LLM token-plan bar) and `video` (3/day video quota)
            // entries. Prefer `general` when present, otherwise skip
            // `video` so video exhaustion never falsely gates LLM routing.
            let general_entries: Vec<&serde_json::Value> = entries
                .iter()
                .filter(|e| {
                    e.get("model_name")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|n| n.eq_ignore_ascii_case("general"))
                })
                .collect();
            let selected: Vec<&serde_json::Value> = if !general_entries.is_empty() {
                general_entries
            } else {
                let non_video: Vec<&serde_json::Value> = entries
                    .iter()
                    .filter(|e| {
                        !e.get("model_name")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|n| n.eq_ignore_ascii_case("video"))
                    })
                    .collect();
                if !non_video.is_empty() {
                    non_video
                } else {
                    entries.iter().collect()
                }
            };
            let mut paired_interval: Option<(f64, Option<u64>)> = None;
            let mut paired_weekly: Option<(f64, Option<u64>)> = None;
            let mut fallback_interval_ms: Option<u64> = None;
            let mut fallback_weekly_ms: Option<u64> = None;
            for entry in selected {
                let (interval, weekly) = extract_entry_percentages(entry);
                let (int_ms, wk_ms) = extract_entry_times(entry);
                paired_interval = fold_paired_min(paired_interval, interval, int_ms);
                paired_weekly = fold_paired_min(paired_weekly, weekly, wk_ms);
                fallback_interval_ms = fold_min_u64(fallback_interval_ms, int_ms);
                fallback_weekly_ms = fold_min_u64(fallback_weekly_ms, wk_ms);
            }
            let (min_interval, min_interval_ms) = match paired_interval {
                Some((pct, ms)) => (Some(pct), ms),
                None => (None, fallback_interval_ms),
            };
            let (min_weekly, min_weekly_ms) = match paired_weekly {
                Some((pct, ms)) => (Some(pct), ms),
                None => (None, fallback_weekly_ms),
            };
            ((min_interval, min_weekly), (min_interval_ms, min_weekly_ms))
        } else {
            let target = body
                .get("data")
                .filter(|data| data.is_object())
                .unwrap_or(body);
            let (mut interval, mut weekly) = extract_entry_percentages(target);
            let (mut interval_ms, mut weekly_ms) = extract_entry_times(target);
            if interval.is_none() || weekly.is_none() {
                let (top_interval, top_weekly) = extract_entry_percentages(body);
                interval = interval.or(top_interval);
                weekly = weekly.or(top_weekly);
            }
            if interval_ms.is_none() || weekly_ms.is_none() {
                let (top_int_ms, top_wk_ms) = extract_entry_times(body);
                interval_ms = interval_ms.or(top_int_ms);
                weekly_ms = weekly_ms.or(top_wk_ms);
            }
            ((interval, weekly), (interval_ms, weekly_ms))
        };

        if interval_remaining_pct.is_none() && weekly_remaining_pct.is_none() {
            return None;
        }

        Some(QuotaSnapshot {
            interval_remaining_pct,
            weekly_remaining_pct,
            interval_remains_ms,
            weekly_remains_ms,
            captured_at: Instant::now(),
        })
    }
}

fn prune_samples(samples: &mut Vec<QuotaSample>, now: Instant) {
    match now.checked_sub(TELEMETRY_WINDOW) {
        Some(cutoff) => samples.retain(|sample| sample.at >= cutoff && sample.at <= now),
        None => samples.clear(),
    }
    if samples.len() > TELEMETRY_MAX_SAMPLES {
        samples.drain(0..samples.len() - TELEMETRY_MAX_SAMPLES);
    }
}

fn finite_f64(value: Option<&serde_json::Value>) -> Option<f64> {
    let val = value?;
    if let Some(num) = val.as_f64() {
        return num.is_finite().then_some(num);
    }
    if let Some(raw) = val.as_str() {
        let trimmed = raw.trim().trim_end_matches('%').trim();
        return trimmed.parse::<f64>().ok().filter(|v| v.is_finite());
    }
    None
}

fn fold_paired_min(
    acc: Option<(f64, Option<u64>)>,
    pct: Option<f64>,
    remains_ms: Option<u64>,
) -> Option<(f64, Option<u64>)> {
    let Some(next_pct) = pct else {
        return acc;
    };
    match acc {
        None => Some((next_pct, remains_ms)),
        Some((acc_pct, acc_ms)) => {
            if next_pct < acc_pct {
                Some((next_pct, remains_ms))
            } else if next_pct > acc_pct {
                Some((acc_pct, acc_ms))
            } else {
                // On exact percentage tie, keep the larger/more conservative
                // countdown (or None if either entry lacks one) so taper floors
                // never fire prematurely.
                let tied_ms = match (acc_ms, remains_ms) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (None, _) | (_, None) => None,
                };
                Some((acc_pct, tied_ms))
            }
        }
    }
}

fn fold_min_u64(acc: Option<u64>, next: Option<u64>) -> Option<u64> {
    match (acc, next) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

const MIN_PLAUSIBLE_EPOCH_MS: u64 = 1_000_000_000_000;

fn parse_ms_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    let val = value?;
    let parsed = if let Some(n) = val.as_u64() {
        Some(n)
    } else if let Some(n) = val.as_i64() {
        (n > 0).then_some(n as u64)
    } else if let Some(n) = val.as_f64() {
        if n.is_finite() && n > 0.0 && n <= u64::MAX as f64 {
            Some(n.round() as u64)
        } else {
            None
        }
    } else if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if let Ok(n) = trimmed.parse::<u64>() {
            Some(n)
        } else if let Ok(n) = trimmed.parse::<f64>() {
            if n.is_finite() && n > 0.0 && n <= u64::MAX as f64 {
                Some(n.round() as u64)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    parsed.filter(|&n| n > 0)
}

fn current_unix_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
}

fn end_time_remains_ms(value: Option<&serde_json::Value>) -> Option<u64> {
    let end_ms = parse_ms_u64(value)?;
    if end_ms < MIN_PLAUSIBLE_EPOCH_MS {
        tracing::debug!(
            end_ms,
            min_epoch_ms = MIN_PLAUSIBLE_EPOCH_MS,
            "Ignoring implausible end_time below epoch-ms threshold (likely epoch seconds)"
        );
        return None;
    }
    let now_ms = current_unix_ms()?;
    if end_ms <= now_ms {
        tracing::debug!(
            end_ms,
            now_ms,
            "Ignoring stale end_time at or before current unix time"
        );
        return None;
    }
    Some(end_ms - now_ms)
}

fn extract_entry_times(entry: &serde_json::Value) -> (Option<u64>, Option<u64>) {
    let interval_ms = parse_ms_u64(entry.get("remains_time"))
        .or_else(|| parse_ms_u64(entry.get("interval_remains_ms")))
        .or_else(|| end_time_remains_ms(entry.get("end_time")));
    let weekly_ms = parse_ms_u64(entry.get("weekly_remains_time"))
        .or_else(|| parse_ms_u64(entry.get("weekly_remains_ms")))
        .or_else(|| end_time_remains_ms(entry.get("weekly_end_time")));
    (interval_ms, weekly_ms)
}

fn extract_entry_percentages(entry: &serde_json::Value) -> (Option<f64>, Option<f64>) {
    let interval_exhausted = entry
        .get("current_interval_status")
        .and_then(serde_json::Value::as_i64)
        == Some(2);

    let interval = if interval_exhausted {
        Some(0.0)
    } else if let Some(rem) = finite_f64(entry.get("current_interval_remaining_percent")) {
        Some(rem.clamp(0.0, 100.0))
    } else if let Some(used) = finite_f64(entry.get("current_interval_used_percent")) {
        Some((100.0 - used).clamp(0.0, 100.0))
    } else {
        finite_f64(entry.get("interval_remaining_pct")).map(|rem| rem.clamp(0.0, 100.0))
    };

    let weekly_exhausted = entry
        .get("current_weekly_status")
        .and_then(serde_json::Value::as_i64)
        == Some(2);

    let weekly = if weekly_exhausted {
        Some(0.0)
    } else if let Some(rem) = finite_f64(entry.get("current_weekly_remaining_percent")) {
        Some(rem.clamp(0.0, 100.0))
    } else if let Some(used) = finite_f64(entry.get("current_weekly_used_percent")) {
        Some((100.0 - used).clamp(0.0, 100.0))
    } else {
        finite_f64(entry.get("weekly_remaining_pct")).map(|rem| rem.clamp(0.0, 100.0))
    };

    (interval, weekly)
}

fn expand_home_prefix(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

async fn poll_once(
    client: &reqwest::Client,
    name: &str,
    src: &QuotaSourceConfig,
) -> Option<QuotaSnapshot> {
    match src.kind {
        QuotaSourceKind::MinimaxRemainsPercent => {
            let Some(url) = src.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
                tracing::warn!(source = %name, "Quota source missing url");
                return None;
            };
            let mut req = client
                .get(url)
                .timeout(Duration::from_millis(src.request_timeout_ms.max(1)));
            if let Some(api_key) = src
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
            {
                req = req.bearer_auth(api_key);
            }
            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(err) => {
                    tracing::warn!(source = %name, error = %err, "Quota poll HTTP request failed");
                    return None;
                }
            };
            if resp.status() != reqwest::StatusCode::OK {
                tracing::warn!(
                    source = %name,
                    status = %resp.status(),
                    "Quota poll returned non-200 status; leaving prior snapshot untouched"
                );
                return None;
            }
            let body: serde_json::Value = match resp.json().await {
                Ok(body) => body,
                Err(err) => {
                    tracing::warn!(source = %name, error = %err, "Quota poll JSON decode failed");
                    return None;
                }
            };
            let parsed = QuotaTracker::parse_minimax_remains_percent(&body);
            if parsed.is_none() {
                tracing::warn!(source = %name, "Quota poll returned unusable payload");
            }
            parsed
        }
        QuotaSourceKind::FileSnapshot => {
            let Some(raw_path) = src
                .snapshot_file
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            else {
                tracing::warn!(source = %name, "Quota source missing snapshotFile");
                return None;
            };
            let path = expand_home_prefix(raw_path);
            let mut open_opts = tokio::fs::OpenOptions::new();
            open_opts.read(true);
            #[cfg(unix)]
            open_opts.custom_flags(libc::O_NONBLOCK);
            let mut file = match open_opts.open(&path).await {
                Ok(file) => file,
                Err(err) => {
                    tracing::warn!(
                        source = %name,
                        path = %path.display(),
                        error = %err,
                        "Quota file snapshot open failed"
                    );
                    return None;
                }
            };
            let meta = match file.metadata().await {
                Ok(meta) => meta,
                Err(err) => {
                    tracing::warn!(
                        source = %name,
                        path = %path.display(),
                        error = %err,
                        "Quota file snapshot metadata failed"
                    );
                    return None;
                }
            };
            if !meta.is_file() {
                tracing::warn!(
                    source = %name,
                    path = %path.display(),
                    "Quota file snapshot path is not a regular file; skipping"
                );
                return None;
            }
            let mut contents = String::new();
            if let Err(err) = file.read_to_string(&mut contents).await {
                tracing::warn!(
                    source = %name,
                    path = %path.display(),
                    error = %err,
                    "Quota file snapshot read failed"
                );
                return None;
            }
            let body: serde_json::Value = match serde_json::from_str(&contents) {
                Ok(body) => body,
                Err(err) => {
                    tracing::warn!(
                        source = %name,
                        path = %path.display(),
                        error = %err,
                        "Quota file snapshot JSON decode failed"
                    );
                    return None;
                }
            };
            let parsed = QuotaTracker::parse_minimax_remains_percent(&body).map(|mut snap| {
                // A file snapshot is only as fresh as the file. Stamping it at
                // read time would let a dead watcher's last payload look new on
                // every poll, so the age comes from the file's own mtime.
                if let Ok(modified) = meta.modified() {
                    if let Ok(age) = modified.elapsed() {
                        if let Some(stamped) = Instant::now().checked_sub(age) {
                            snap.captured_at = stamped;
                        }
                    }
                }
                snap
            });
            if parsed.is_none() {
                tracing::warn!(
                    source = %name,
                    path = %path.display(),
                    "Quota file snapshot contained unusable payload"
                );
            }
            parsed
        }
    }
}

/// Supervised group of background quota polling tasks that can be cancelled
/// and awaited cleanly across hot-reloads or shutdown.
#[derive(Debug)]
pub struct QuotaPollerSupervisor {
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl QuotaPollerSupervisor {
    /// Spawn one supervised polling task per configured `Router.quotaSources` entry.
    pub fn spawn(config: &Config, tracker: Arc<QuotaTracker>) -> Self {
        let cancel = CancellationToken::new();
        let tasks = TaskTracker::new();
        for (name, src) in &config.router().quota_sources {
            let name = name.clone();
            let src = src.clone();
            let tracker = tracker.clone();
            let client = config.http_client().clone();
            let token = cancel.clone();
            tasks.spawn(run_quota_poller_loop(client, name, src, tracker, token));
        }
        tasks.close();
        Self { cancel, tasks }
    }

    /// Cancel all active polling tasks (including any in-flight `poll_once`)
    /// and wait for them to exit cleanly. `file_snapshot` sources are
    /// restricted to regular files so cancelled polls cannot wedge
    /// blocking-pool threads.
    pub async fn stop(self) {
        self.cancel.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

impl Drop for QuotaPollerSupervisor {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn run_quota_poller_loop(
    client: reqwest::Client,
    name: String,
    src: QuotaSourceConfig,
    tracker: Arc<QuotaTracker>,
    cancel: CancellationToken,
) {
    let mut ticker = tokio::time::interval(Duration::from_millis(src.poll_interval_ms.max(1)));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_logged: Option<(Option<f64>, Option<f64>)> = None;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let snapshot = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            snapshot = poll_once(&client, &name, &src) => snapshot,
        };
        if let Some(snapshot) = snapshot {
            let current = (
                snapshot.interval_remaining_pct,
                snapshot.weekly_remaining_pct,
            );
            if last_logged != Some(current) {
                tracing::info!(
                    source = %name,
                    interval_remaining_pct = ?snapshot.interval_remaining_pct,
                    weekly_remaining_pct = ?snapshot.weekly_remaining_pct,
                    "Quota snapshot updated"
                );
                last_logged = Some(current);
            }
            if cancel.is_cancelled() {
                break;
            }
            tracker.update(&name, snapshot);
        }
    }
}

/// Spawn one background polling task per configured `Router.quotaSources` entry.
///
/// Each task polls immediately on startup and then repeats every
/// `poll_interval_ms`. Failed or invalid polls leave any existing snapshot
/// untouched so it expires naturally after `stale_after_ms` and fails open.
pub fn spawn_quota_pollers(config: &Config, tracker: Arc<QuotaTracker>) {
    let cancel = CancellationToken::new();
    for (name, src) in &config.router().quota_sources {
        let name = name.clone();
        let src = src.clone();
        let tracker = tracker.clone();
        let client = config.http_client().clone();
        let token = cancel.clone();
        tokio::spawn(run_quota_poller_loop(client, name, src, tracker, token));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_minimax_used_percent_computes_remaining() {
        let payload = json!({
            "base_resp": {"status_code": 0, "status_msg": "success"},
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_used_percent": 20.0,
                    "current_weekly_used_percent": 35.5
                }
            ]
        });
        let snap = QuotaTracker::parse_minimax_remains_percent(&payload).expect("valid payload");
        assert!((snap.interval_remaining_pct.unwrap() - 80.0).abs() < 1e-9);
        assert!((snap.weekly_remaining_pct.unwrap() - 64.5).abs() < 1e-9);
    }

    #[test]
    fn parse_minimax_remaining_percent_takes_minimum_across_entries() {
        let payload = json!({
            "base_resp": {"status_code": 0},
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_remaining_percent": 85.0,
                    "current_weekly_remaining_percent": 90.0
                },
                {
                    "model_name": "MiniMax-M3.1-Flash",
                    "current_interval_remaining_percent": 42.0,
                    "current_weekly_used_percent": 25.0
                }
            ]
        });
        let snap = QuotaTracker::parse_minimax_remains_percent(&payload).expect("valid payload");
        assert!((snap.interval_remaining_pct.unwrap() - 42.0).abs() < 1e-9);
        assert!((snap.weekly_remaining_pct.unwrap() - 75.0).abs() < 1e-9);
    }

    #[test]
    fn parse_minimax_interval_status_2_forces_zero_remaining() {
        let payload = json!({
            "base_resp": {"status_code": 0},
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_status": 2,
                    "current_interval_remaining_percent": 60.0,
                    "current_weekly_remaining_percent": 50.0
                }
            ]
        });
        let snap = QuotaTracker::parse_minimax_remains_percent(&payload).expect("valid payload");
        assert_eq!(snap.interval_remaining_pct, Some(0.0));
        assert_eq!(snap.weekly_remaining_pct, Some(50.0));
    }

    #[test]
    fn parse_minimax_nonzero_base_resp_returns_none() {
        let payload = json!({
            "base_resp": {"status_code": 1004, "status_msg": "auth failed"},
            "model_remains": [
                {"current_interval_remaining_percent": 90.0}
            ]
        });
        assert!(QuotaTracker::parse_minimax_remains_percent(&payload).is_none());
    }

    #[test]
    fn parse_minimax_empty_or_unparseable_returns_none() {
        assert!(QuotaTracker::parse_minimax_remains_percent(&json!({})).is_none());
        assert!(
            QuotaTracker::parse_minimax_remains_percent(&json!({"model_remains": []})).is_none()
        );
        assert!(QuotaTracker::parse_minimax_remains_percent(
            &json!({"model_remains": [{"foo": "bar"}]})
        )
        .is_none());
    }

    #[test]
    fn parse_file_snapshot_top_level_fields() {
        let payload = json!({
            "interval_remaining_pct": 72.5,
            "weekly_remaining_pct": 88.0
        });
        let snap = QuotaTracker::parse_minimax_remains_percent(&payload).expect("file snapshot");
        assert_eq!(snap.interval_remaining_pct, Some(72.5));
        assert_eq!(snap.weekly_remaining_pct, Some(88.0));
    }

    #[test]
    fn telemetry_burn_rate_uses_rolling_window_and_resets_on_rollover() {
        let tracker = QuotaTracker::new();
        let now = Instant::now();

        // Expired samples are outside the 15-minute window.
        tracker.record_telemetry_sample("plan", Some(90.0), now - Duration::from_secs(3600));
        // Two in-window samples drop 10 percentage points in 10 minutes.
        tracker.record_telemetry_sample("plan", Some(60.0), now - Duration::from_secs(600));
        tracker.record_telemetry_sample("plan", Some(50.0), now);

        let telemetry = tracker
            .telemetry_at("plan", now)
            .expect("in-window telemetry");
        assert_eq!(telemetry.source, "plan");
        assert_eq!(telemetry.sample_count, 2);
        assert_eq!(telemetry.window_duration, Duration::from_secs(900));
        assert!((telemetry.burn_rate_pct_per_hour - 60.0).abs() < 1e-9);
        assert!((telemetry.urgency_pct_per_hour - 60.0).abs() < 1e-9);

        // A rollover replenishes remaining percentage; the pre-rollover
        // baseline must be discarded rather than producing a negative slope.
        tracker.record_telemetry_sample("plan", Some(95.0), now + Duration::from_secs(1));
        let reset = tracker
            .telemetry_at("plan", now + Duration::from_secs(1))
            .expect("post-rollover telemetry");
        assert_eq!(reset.sample_count, 1);
        assert_eq!(reset.burn_rate_pct_per_hour, 0.0);
        assert_eq!(reset.urgency_pct_per_hour, 0.0);
    }

    #[test]
    fn telemetry_retains_at_most_sixty_samples_per_source() {
        let tracker = QuotaTracker::new();
        let now = Instant::now();
        for index in 0..70 {
            tracker.record_telemetry_sample(
                "plan",
                Some(100.0 - index as f64),
                now - Duration::from_secs(600 - index),
            );
        }
        let telemetry = tracker.telemetry_at("plan", now).unwrap();
        assert_eq!(telemetry.sample_count, 60);
    }

    #[test]
    fn tracker_stale_snapshot_returns_none_fail_open() {
        let tracker = QuotaTracker::new();
        assert!(tracker
            .snapshot_if_fresh("missing", Duration::from_secs(60))
            .is_none());

        let old_instant = Instant::now() - Duration::from_secs(120);
        tracker.update(
            "minimax",
            QuotaSnapshot {
                interval_remaining_pct: Some(15.0),
                weekly_remaining_pct: Some(20.0),
                interval_remains_ms: None,
                weekly_remains_ms: None,
                captured_at: old_instant,
            },
        );
        assert!(tracker
            .snapshot_if_fresh("minimax", Duration::from_secs(60))
            .is_none());

        tracker.update(
            "minimax",
            QuotaSnapshot {
                interval_remaining_pct: Some(75.0),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: None,
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let fresh = tracker
            .snapshot_if_fresh("minimax", Duration::from_secs(60))
            .expect("fresh snapshot");
        assert_eq!(fresh.interval_remaining_pct, Some(75.0));
    }

    #[tokio::test]
    async fn file_snapshot_poller_reads_and_updates_tracker() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("quota.json");
        std::fs::write(
            &file_path,
            serde_json::to_vec(&json!({
                "interval_remaining_pct": 63.0,
                "weekly_remaining_pct": 91.0
            }))
            .unwrap(),
        )
        .unwrap();

        let src = QuotaSourceConfig {
            kind: QuotaSourceKind::FileSnapshot,
            url: None,
            api_key: None,
            poll_interval_ms: 5000,
            stale_after_ms: 60000,
            request_timeout_ms: 1000,
            snapshot_file: Some(file_path.to_str().unwrap().to_string()),
            unknown_fields: Default::default(),
        };
        let client = reqwest::Client::new();
        let snap = poll_once(&client, "local_file", &src)
            .await
            .expect("file snapshot should parse");
        assert_eq!(snap.interval_remaining_pct, Some(63.0));
        assert_eq!(snap.weekly_remaining_pct, Some(91.0));
    }

    #[tokio::test]
    async fn file_snapshot_non_regular_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let src = QuotaSourceConfig {
            kind: QuotaSourceKind::FileSnapshot,
            url: None,
            api_key: None,
            poll_interval_ms: 5000,
            stale_after_ms: 60000,
            request_timeout_ms: 1000,
            snapshot_file: Some(dir.path().to_str().unwrap().to_string()),
            unknown_fields: Default::default(),
        };
        let client = reqwest::Client::new();
        assert!(poll_once(&client, "dir_source", &src).await.is_none());

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let fifo_path = dir.path().join("snapshot.fifo");
            let c_path = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
            // Safety: `c_path` is a valid NUL-terminated path inside our owned tempdir.
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
            let fifo_src = QuotaSourceConfig {
                snapshot_file: Some(fifo_path.to_str().unwrap().to_string()),
                ..src
            };
            let res = tokio::time::timeout(
                Duration::from_secs(1),
                poll_once(&client, "fifo_source", &fifo_src),
            )
            .await
            .expect("poll_once must not block on a FIFO with no writer");
            assert!(
                res.is_none(),
                "FIFO snapshot must be rejected as non-regular"
            );
        }
    }

    #[tokio::test]
    async fn file_snapshot_freshness_comes_from_the_file_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("quota.json");
        std::fs::write(
            &file_path,
            serde_json::to_vec(&json!({"interval_remaining_pct": 63.0})).unwrap(),
        )
        .unwrap();
        // Age the file without sleeping: the snapshot must inherit this age.
        let file = std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
            .unwrap();
        drop(file);

        let src = QuotaSourceConfig {
            kind: QuotaSourceKind::FileSnapshot,
            url: None,
            api_key: None,
            poll_interval_ms: 5000,
            stale_after_ms: 60000,
            request_timeout_ms: 1000,
            snapshot_file: Some(file_path.to_str().unwrap().to_string()),
            unknown_fields: Default::default(),
        };
        let client = reqwest::Client::new();
        let snap = poll_once(&client, "aged_file", &src)
            .await
            .expect("aged file snapshot still parses");
        assert!(
            snap.captured_at.elapsed() >= Duration::from_secs(599),
            "the snapshot must carry the file's age, not the read time"
        );
    }

    #[test]
    fn parse_live_minimax_percent_strings_prefers_general_over_video() {
        let payload = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "current_interval_used_percent": "10%",
                    "current_interval_status": 1,
                    "current_weekly_used_percent": "21%",
                    "current_weekly_status": 1
                },
                {
                    "model_name": "video",
                    "current_interval_used_percent": "100%",
                    "current_interval_status": 2,
                    "current_weekly_used_percent": "100%",
                    "current_weekly_status": 2
                }
            ],
            "base_resp": {"status_code": 0, "status_msg": "success"}
        });
        let snap = QuotaTracker::parse_minimax_remains_percent(&payload)
            .expect("live string-percent payload should parse");
        assert!((snap.interval_remaining_pct.unwrap() - 90.0).abs() < 1e-9);
        assert!((snap.weekly_remaining_pct.unwrap() - 79.0).abs() < 1e-9);
        assert_eq!(snap.interval_remains_ms, None);
        assert_eq!(snap.weekly_remains_ms, None);
    }

    #[test]
    fn parse_live_minimax_captures_remains_time_and_end_time_fallback() {
        let now_ms = current_unix_ms().expect("unix time");
        let future_end = now_ms + 3_600_000;
        let payload = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "current_interval_used_percent": 30.0,
                    "current_weekly_used_percent": 20.0,
                    "remains_time": 1_800_000,
                    "end_time": future_end,
                    "weekly_remains_time": 172_800_000,
                    "weekly_end_time": now_ms + 200_000_000
                },
                {
                    "model_name": "video",
                    "current_interval_used_percent": 100.0,
                    "remains_time": 10
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let snap = QuotaTracker::parse_minimax_remains_percent(&payload).expect("valid payload");
        assert_eq!(snap.interval_remains_ms, Some(1_800_000));
        assert_eq!(snap.weekly_remains_ms, Some(172_800_000));

        // When remains_time is absent or invalid, fall back to end_time - now_ms, clamped at 0.
        let fallback_payload = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "current_interval_used_percent": 25.0,
                    "current_weekly_used_percent": 15.0,
                    "remains_time": -10,
                    "end_time": now_ms + 600_000,
                    "weekly_remains_time": "not-a-number",
                    "weekly_end_time": now_ms.saturating_sub(5_000)
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let fallback = QuotaTracker::parse_minimax_remains_percent(&fallback_payload)
            .expect("fallback payload");
        let int_ms = fallback.interval_remains_ms.expect("end_time fallback");
        assert!(
            (590_000..=600_000).contains(&int_ms),
            "expected ~600_000ms, got {int_ms}"
        );
        assert_eq!(fallback.weekly_remains_ms, None);

        // Multiple non-general entries keep the interval countdown paired with
        // the lowest remaining percentage (60% -> 900_000ms), while dimensions
        // without percentages still fold countdowns.
        let multi = json!({
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_remaining_percent": 60.0,
                    "remains_time": 900_000,
                    "weekly_remains_time": 50_000_000
                },
                {
                    "model_name": "MiniMax-M3.1-Flash",
                    "current_interval_remaining_percent": 80.0,
                    "remains_time": 300_000,
                    "weekly_remains_time": 80_000_000
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let folded = QuotaTracker::parse_minimax_remains_percent(&multi).expect("folded payload");
        assert_eq!(folded.interval_remains_ms, Some(900_000));
        assert_eq!(folded.weekly_remains_ms, Some(50_000_000));
    }

    #[test]
    fn parse_minimax_pairs_lowest_pct_with_its_own_remains_ms() {
        let three_hours_ms = 3 * 3_600_000;
        let one_minute_ms = 60_000;
        let forty_eight_hours_ms = 48 * 3_600_000;
        let five_minutes_ms = 5 * 60_000;

        let entry_a = json!({
            "model_name": "MiniMax-M4",
            "current_interval_remaining_percent": 10.0,
            "remains_time": three_hours_ms,
            "current_weekly_remaining_percent": 15.0,
            "weekly_remains_time": forty_eight_hours_ms
        });
        let entry_b = json!({
            "model_name": "MiniMax-M3.1-Flash",
            "current_interval_remaining_percent": 90.0,
            "remains_time": one_minute_ms,
            "current_weekly_remaining_percent": 85.0,
            "weekly_remains_time": five_minutes_ms
        });

        for entries in [[entry_a.clone(), entry_b.clone()], [entry_b, entry_a]] {
            let payload = json!({
                "model_remains": entries,
                "base_resp": {"status_code": 0}
            });
            let snap =
                QuotaTracker::parse_minimax_remains_percent(&payload).expect("paired payload");
            assert_eq!(snap.interval_remaining_pct, Some(10.0));
            assert_eq!(snap.interval_remains_ms, Some(three_hours_ms));
            assert_eq!(snap.weekly_remaining_pct, Some(15.0));
            assert_eq!(snap.weekly_remains_ms, Some(forty_eight_hours_ms));
        }

        // Exact percentage tie keeps the larger (more conservative) remains_ms.
        let tie_larger = json!({
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_remaining_percent": 10.0,
                    "remains_time": one_minute_ms,
                    "current_weekly_remaining_percent": 20.0,
                    "weekly_remains_time": five_minutes_ms
                },
                {
                    "model_name": "MiniMax-M3.1-Flash",
                    "current_interval_remaining_percent": 10.0,
                    "remains_time": three_hours_ms,
                    "current_weekly_remaining_percent": 20.0,
                    "weekly_remains_time": forty_eight_hours_ms
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let tied = QuotaTracker::parse_minimax_remains_percent(&tie_larger).expect("tied payload");
        assert_eq!(tied.interval_remaining_pct, Some(10.0));
        assert_eq!(tied.interval_remains_ms, Some(three_hours_ms));
        assert_eq!(tied.weekly_remaining_pct, Some(20.0));
        assert_eq!(tied.weekly_remains_ms, Some(forty_eight_hours_ms));

        // Exact percentage tie where either lacks remains_ms resolves to None.
        let tie_missing = json!({
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_remaining_percent": 10.0,
                    "current_weekly_remaining_percent": 20.0,
                    "weekly_remains_time": five_minutes_ms
                },
                {
                    "model_name": "MiniMax-M3.1-Flash",
                    "current_interval_remaining_percent": 10.0,
                    "remains_time": one_minute_ms,
                    "current_weekly_remaining_percent": 20.0
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let tied_none = QuotaTracker::parse_minimax_remains_percent(&tie_missing)
            .expect("tie missing remains_ms");
        assert_eq!(tied_none.interval_remaining_pct, Some(10.0));
        assert_eq!(tied_none.interval_remains_ms, None);
        assert_eq!(tied_none.weekly_remaining_pct, Some(20.0));
        assert_eq!(tied_none.weekly_remains_ms, None);

        // Lowest pct lacking remains_ms does not adopt remains_ms from a higher-pct entry.
        let lowest_missing_ms = json!({
            "model_remains": [
                {
                    "model_name": "MiniMax-M4",
                    "current_interval_remaining_percent": 10.0,
                    "current_weekly_remaining_percent": 15.0
                },
                {
                    "model_name": "MiniMax-M3.1-Flash",
                    "current_interval_remaining_percent": 90.0,
                    "remains_time": one_minute_ms,
                    "current_weekly_remaining_percent": 85.0,
                    "weekly_remains_time": five_minutes_ms
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let no_leak = QuotaTracker::parse_minimax_remains_percent(&lowest_missing_ms)
            .expect("lowest pct without remains_ms");
        assert_eq!(no_leak.interval_remaining_pct, Some(10.0));
        assert_eq!(no_leak.interval_remains_ms, None);
        assert_eq!(no_leak.weekly_remaining_pct, Some(15.0));
        assert_eq!(no_leak.weekly_remains_ms, None);
    }

    #[test]
    fn parse_live_captured_remains_percent_and_rejects_zero_and_epoch_seconds() {
        // Verbatim live-captured MiniMax remains_percent timing shape (2026-12-10, HTTP 200).
        let live_payload = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "start_time": 1_796_878_800_000_u64,
                    "end_time": 1_796_896_800_000_u64,
                    "remains_time": 1_629_111_u64,
                    "weekly_start_time": 1_796_601_600_000_u64,
                    "weekly_end_time": 1_797_206_400_000_u64,
                    "weekly_remains_time": 311_229_111_u64,
                    "current_interval_used_percent": 12.0,
                    "current_weekly_used_percent": 35.0
                }
            ],
            "base_resp": {"status_code": 0, "status_msg": "success"}
        });
        let live_snap = QuotaTracker::parse_minimax_remains_percent(&live_payload)
            .expect("live capture must parse");
        assert_eq!(live_snap.interval_remains_ms, Some(1_629_111));
        assert_eq!(live_snap.weekly_remains_ms, Some(311_229_111));
        assert!((live_snap.interval_remaining_pct.unwrap() - 88.0).abs() < 1e-9);
        assert!((live_snap.weekly_remaining_pct.unwrap() - 65.0).abs() < 1e-9);

        // Zero sentinel in remains_time / weekly_remains_time must resolve to None.
        assert_eq!(parse_ms_u64(Some(&json!(0))), None);
        assert_eq!(parse_ms_u64(Some(&json!("0"))), None);
        assert_eq!(parse_ms_u64(Some(&json!(0.4))), None);
        let zero_sentinel = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "current_interval_remaining_percent": 50.0,
                    "remains_time": 0,
                    "weekly_remains_time": 0
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let zero_snap = QuotaTracker::parse_minimax_remains_percent(&zero_sentinel)
            .expect("zero sentinel payload still parses percentages");
        assert_eq!(zero_snap.interval_remains_ms, None);
        assert_eq!(zero_snap.weekly_remains_ms, None);

        // Epoch-seconds end_time (< 1e12) must return None instead of Some(0).
        assert_eq!(end_time_remains_ms(Some(&json!(1_796_896_800_u64))), None);
        let epoch_secs_payload = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "current_interval_remaining_percent": 50.0,
                    "end_time": 1_796_896_800_u64,
                    "weekly_end_time": 1_797_206_400_u64
                }
            ],
            "base_resp": {"status_code": 0}
        });
        let epoch_secs_snap = QuotaTracker::parse_minimax_remains_percent(&epoch_secs_payload)
            .expect("epoch-seconds payload parses percentages");
        assert_eq!(epoch_secs_snap.interval_remains_ms, None);
        assert_eq!(epoch_secs_snap.weekly_remains_ms, None);
    }

    #[test]
    fn effective_remains_ms_decays_smoothly_and_saturates_at_zero() {
        let snap = QuotaSnapshot {
            interval_remaining_pct: Some(50.0),
            weekly_remaining_pct: Some(80.0),
            interval_remains_ms: Some(120_000),
            weekly_remains_ms: Some(10_000),
            captured_at: Instant::now() - Duration::from_secs(30),
        };
        let eff_int = snap.effective_interval_remains_ms().expect("interval ms");
        assert!(
            (85_000..=90_000).contains(&eff_int),
            "expected ~90_000ms after 30s elapsed, got {eff_int}"
        );
        assert_eq!(snap.effective_weekly_remains_ms(), Some(0));

        let without_times = QuotaSnapshot::new(Some(50.0), Some(80.0));
        assert_eq!(without_times.effective_interval_remains_ms(), None);
        assert_eq!(without_times.effective_weekly_remains_ms(), None);
    }

    #[test]
    fn retain_sources_prunes_removed_and_keeps_active() {
        let tracker = QuotaTracker::new();
        let now = Instant::now();
        for name in ["alpha", "beta", "gamma"] {
            tracker.update(
                name,
                QuotaSnapshot {
                    interval_remaining_pct: Some(50.0),
                    weekly_remaining_pct: Some(60.0),
                    interval_remains_ms: None,
                    weekly_remains_ms: None,
                    captured_at: now,
                },
            );
        }

        let active: HashSet<&str> = ["alpha", "gamma"].into_iter().collect();
        tracker.retain_sources(&active);

        assert!(tracker
            .snapshot_if_fresh("alpha", Duration::from_secs(60))
            .is_some());
        assert!(tracker
            .snapshot_if_fresh("beta", Duration::from_secs(60))
            .is_none());
        assert!(tracker
            .snapshot_if_fresh("gamma", Duration::from_secs(60))
            .is_some());

        tracker.retain_sources(&HashSet::new());
        assert!(tracker
            .snapshot_if_fresh("alpha", Duration::from_secs(60))
            .is_none());
        assert!(tracker
            .snapshot_if_fresh("gamma", Duration::from_secs(60))
            .is_none());
    }

    struct SlowPollerFixture {
        _dir: tempfile::TempDir,
        supervisor: QuotaPollerSupervisor,
        hit_rx: Option<tokio::sync::oneshot::Receiver<()>>,
        _hang_task: Option<tokio::task::JoinHandle<()>>,
    }

    async fn spawn_supervisor_with_slow_http_and_file() -> SlowPollerFixture {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("snapshot.json");
        std::fs::write(
            &snapshot_path,
            serde_json::to_vec(&json!({
                "interval_remaining_pct": 88.0,
                "weekly_remaining_pct": 92.0
            }))
            .unwrap(),
        )
        .unwrap();

        let mut quota_sources = json!({
            "file_src": {
                "kind": "file_snapshot",
                "snapshotFile": snapshot_path.to_str().unwrap(),
                "pollIntervalMs": 60000,
                "staleAfterMs": 120000,
                "requestTimeoutMs": 1000
            }
        });
        let (hit_rx, hang_task) = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => {
                let addr = listener.local_addr().unwrap();
                quota_sources["slow_http"] = json!({
                    "kind": "minimax_remains_percent",
                    "url": format!("http://{addr}/slow"),
                    "pollIntervalMs": 60000,
                    "staleAfterMs": 120000,
                    "requestTimeoutMs": 30000
                });
                let (hit_tx, hit_rx) = tokio::sync::oneshot::channel::<()>();
                let task = tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut held = Vec::new();
                    let mut hit_tx = Some(hit_tx);
                    while let Ok((mut stream, _)) = listener.accept().await {
                        let mut buf = [0u8; 256];
                        if stream.read(&mut buf).await.unwrap_or(0) > 0 {
                            if let Some(tx) = hit_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        held.push(stream);
                    }
                });
                (Some(hit_rx), Some(task))
            }
            Err(err) => {
                eprintln!(
                    "skipping slow_http in-flight cancellation assertion: failed to bind 127.0.0.1:0: {err}"
                );
                (None, None)
            }
        };

        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            serde_json::to_vec(&json!({
                "Providers": [{
                    "name": "p1",
                    "api_base_url": "http://127.0.0.1:9999/v1",
                    "api_key": "test-key",
                    "models": ["m1"]
                }],
                "Router": {
                    "default": "p1,m1",
                    "quotaSources": quota_sources
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
        let tracker = Arc::new(QuotaTracker::new());
        let supervisor = QuotaPollerSupervisor::spawn(&config, tracker.clone());

        // Wait briefly for the immediate startup poll of file_src to populate.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tracker
            .snapshot_if_fresh("file_src", Duration::from_secs(60))
            .is_none()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "initial file_src poll did not complete in time"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        SlowPollerFixture {
            _dir: dir,
            supervisor,
            hit_rx,
            _hang_task: hang_task,
        }
    }

    #[tokio::test]
    async fn supervisor_stop_cancels_long_poll_interval_and_inflight_poll_promptly() {
        let fixture = spawn_supervisor_with_slow_http_and_file().await;
        if let Some(hit_rx) = fixture.hit_rx {
            tokio::time::timeout(Duration::from_secs(2), hit_rx)
                .await
                .expect("slow_http request did not arrive within 2s")
                .expect("slow_http hit channel closed unexpectedly");
        }

        let start = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), fixture.supervisor.stop())
            .await
            .expect("QuotaPollerSupervisor::stop must finish within 1s");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn supervisor_drop_cancels_background_tasks_cleanly() {
        let fixture = spawn_supervisor_with_slow_http_and_file().await;
        if let Some(hit_rx) = fixture.hit_rx {
            tokio::time::timeout(Duration::from_secs(2), hit_rx)
                .await
                .expect("slow_http request did not arrive within 2s")
                .expect("slow_http hit channel closed unexpectedly");
        }

        let cancel = fixture.supervisor.cancel.clone();
        let tasks = fixture.supervisor.tasks.clone();
        drop(fixture.supervisor);

        assert!(cancel.is_cancelled(), "Drop must cancel supervisor token");
        tokio::time::timeout(Duration::from_secs(1), tasks.wait())
            .await
            .expect("Drop must allow all poller tasks to exit promptly");
    }
}
