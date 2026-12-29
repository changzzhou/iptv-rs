//! M4 update scheduler: startup trigger, interval/time modes and status.

use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Days, NaiveTime, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::config::{Settings, UpdateMode};
use crate::update::UpdateReport;

/// Resolved scheduler behavior derived from legacy INI configuration.
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub open_update: bool,
    pub update_startup: bool,
    pub mode: UpdateMode,
    pub interval: Option<Duration>,
    pub update_times: Vec<NaiveTime>,
    pub time_zone: Tz,
}

impl SchedulerConfig {
    /// Converts runtime settings into scheduler fields.
    pub fn from_settings(settings: &Settings) -> Self {
        let interval = (settings.update_interval_hours > 0.0)
            .then(|| Duration::from_secs_f64(settings.update_interval_hours * 3600.0));
        Self {
            open_update: settings.open_update,
            update_startup: settings.update_startup,
            mode: settings.update_mode,
            interval,
            update_times: settings.update_times.clone(),
            time_zone: settings.time_zone,
        }
    }

    /// Returns whether any scheduled (not merely startup) trigger is enabled.
    pub fn has_recurring_schedule(&self) -> bool {
        match self.mode {
            UpdateMode::Interval => self.interval.is_some(),
            UpdateMode::Time => !self.update_times.is_empty(),
        }
    }
}

/// Serializable scheduler/API status shared with HTTP handlers.
#[derive(Debug, Clone, Serialize)]
pub struct SchedulerSnapshot {
    pub enabled: bool,
    pub update_startup: bool,
    pub mode: String,
    pub interval_seconds: Option<f64>,
    pub update_times: Vec<String>,
    pub time_zone: String,
    pub running: bool,
    pub last_started_at: Option<String>,
    pub last_finished_at: Option<String>,
    pub last_status: Option<String>,
    pub last_run_id: Option<String>,
    pub last_error: Option<String>,
    pub next_run_at: Option<String>,
}

impl Default for SchedulerSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            update_startup: false,
            mode: "interval".to_string(),
            interval_seconds: None,
            update_times: Vec::new(),
            time_zone: "Asia/Shanghai".to_string(),
            running: false,
            last_started_at: None,
            last_finished_at: None,
            last_status: None,
            last_run_id: None,
            last_error: None,
            next_run_at: None,
        }
    }
}

/// Cheaply cloneable shared scheduler status.
#[derive(Debug, Clone, Default)]
pub struct SchedulerStatus {
    inner: Arc<RwLock<SchedulerSnapshot>>,
}

impl SchedulerStatus {
    /// Creates status initialized from a scheduler configuration.
    pub fn for_config(config: &SchedulerConfig) -> Self {
        let status = Self::default();
        let mut snapshot = status.write();
        snapshot.enabled = config.open_update;
        snapshot.update_startup = config.update_startup;
        snapshot.mode = config.mode.to_string();
        snapshot.interval_seconds = config.interval.map(|duration| duration.as_secs_f64());
        snapshot.update_times = config
            .update_times
            .iter()
            .map(|time| time.format("%H:%M").to_string())
            .collect();
        snapshot.time_zone = config.time_zone.name().to_string();
        drop(snapshot);
        status
    }

    /// Returns a copy suitable for JSON serialization.
    pub fn snapshot(&self) -> SchedulerSnapshot {
        self.read().clone()
    }

    /// Records whether the scheduler will run and updates its static fields.
    pub fn update_config(&self, config: &SchedulerConfig) {
        let mut snapshot = self.write();
        snapshot.enabled = config.open_update;
        snapshot.update_startup = config.update_startup;
        snapshot.mode = config.mode.to_string();
        snapshot.interval_seconds = config.interval.map(|duration| duration.as_secs_f64());
        snapshot.update_times = config
            .update_times
            .iter()
            .map(|time| time.format("%H:%M").to_string())
            .collect();
        snapshot.time_zone = config.time_zone.name().to_string();
    }

    /// Sets the computed next trigger time.
    pub fn set_next_run(&self, next: Option<DateTime<Utc>>) {
        self.write().next_run_at = next.map(format_timestamp);
    }

    /// Marks an update as running.
    pub fn mark_running(&self, now: DateTime<Utc>) {
        let mut snapshot = self.write();
        snapshot.running = true;
        snapshot.last_started_at = Some(format_timestamp(now));
        snapshot.last_finished_at = None;
        snapshot.next_run_at = None;
        snapshot.last_error = None;
    }

    /// Marks an update as finished with a terminal status.
    pub fn mark_finished(&self, outcome: &SchedulerRunOutcome, now: DateTime<Utc>) {
        let mut snapshot = self.write();
        snapshot.running = false;
        snapshot.last_finished_at = Some(format_timestamp(now));
        snapshot.last_status = Some(outcome.status.clone());
        snapshot.last_run_id = outcome.run_id.clone();
        snapshot.last_error = outcome.error.clone();
    }

    /// Marks the current update as cancelled during shutdown.
    pub fn mark_cancelled(&self, run_id: Option<String>, now: DateTime<Utc>) {
        let mut snapshot = self.write();
        snapshot.running = false;
        snapshot.last_finished_at = Some(format_timestamp(now));
        snapshot.last_status = Some("cancelled".to_string());
        snapshot.last_run_id = run_id;
        snapshot.last_error = Some("update cancelled during shutdown".to_string());
        snapshot.next_run_at = None;
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, SchedulerSnapshot> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, SchedulerSnapshot> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Result returned by one scheduler-triggered update.
#[derive(Debug, Clone)]
pub struct SchedulerRunOutcome {
    pub status: String,
    pub run_id: Option<String>,
    pub error: Option<String>,
}

impl SchedulerRunOutcome {
    /// Converts a successful update report into scheduler status.
    pub fn from_report(report: &UpdateReport) -> Self {
        Self {
            status: if report.summary.urls == 0 {
                "completed_empty".to_string()
            } else {
                "completed".to_string()
            },
            run_id: Some(report.run_id.clone()),
            error: None,
        }
    }
}

/// Computes the next update timestamp.
///
/// Interval mode adds the interval to the end of the previous run; time mode
/// selects the earliest configured local `HH:MM` strictly after `now_utc`,
/// rolling across midnight and using the configured IANA time zone.
pub fn next_run_at(
    config: &SchedulerConfig,
    now_utc: DateTime<Utc>,
    last_finished_utc: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if !config.open_update {
        return None;
    }
    match config.mode {
        UpdateMode::Interval => {
            let interval = config.interval?;
            let base = last_finished_utc.unwrap_or(now_utc);
            chrono::Duration::from_std(interval)
                .ok()
                .map(|duration| base + duration)
        }
        UpdateMode::Time => next_daily_run(config, now_utc),
    }
}

fn next_daily_run(config: &SchedulerConfig, now_utc: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if config.update_times.is_empty() {
        return None;
    }
    let local_now = now_utc.with_timezone(&config.time_zone);
    let mut best: Option<DateTime<Utc>> = None;
    for day_offset in 0..=3u64 {
        let Some(date) = local_now
            .date_naive()
            .checked_add_days(Days::new(day_offset))
        else {
            continue;
        };
        for time in &config.update_times {
            let naive = date.and_time(*time);
            let Some(candidate) = local_datetime(&config.time_zone, naive) else {
                continue;
            };
            let candidate_utc = candidate.with_timezone(&Utc);
            if candidate_utc <= now_utc {
                continue;
            }
            best = Some(match best {
                Some(current) => current.min(candidate_utc),
                None => candidate_utc,
            });
        }
    }
    best
}

fn local_datetime(tz: &Tz, naive: chrono::NaiveDateTime) -> Option<DateTime<Tz>> {
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| tz.from_local_datetime(&naive).latest())
}

fn format_timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Runs the scheduler loop until cancellation.
///
/// `run` is injected so tests can drive startup/interval timing without
/// touching the network or ffmpeg. A runner that observes the supplied
/// cancellation receiver should return `status = "cancelled"` on shutdown.
pub async fn run_scheduler<F, Fut>(
    config: SchedulerConfig,
    status: SchedulerStatus,
    mut cancel: watch::Receiver<bool>,
    mut run: F,
) where
    F: FnMut(watch::Receiver<bool>) -> Fut,
    Fut: Future<Output = Result<SchedulerRunOutcome, String>>,
{
    status.update_config(&config);
    if !config.open_update {
        info!("update scheduler disabled by open_update=false");
        status.set_next_run(None);
        return;
    }
    if !config.has_recurring_schedule() && !config.update_startup {
        info!("update scheduler has no startup trigger, interval or update_times");
        status.set_next_run(None);
        return;
    }

    let mut last_finished: Option<DateTime<Utc>> = None;
    let mut startup_pending = config.update_startup;

    loop {
        if is_cancelled(&cancel) {
            break;
        }

        if startup_pending {
            startup_pending = false;
        } else {
            let Some(next) = next_run_at(&config, Utc::now(), last_finished) else {
                status.set_next_run(None);
                break;
            };
            status.set_next_run(Some(next));
            let delay = (next - Utc::now())
                .to_std()
                .unwrap_or_else(|_| Duration::from_millis(0));
            if !wait_or_cancel(&mut cancel, delay).await {
                break;
            }
            if is_cancelled(&cancel) {
                break;
            }
        }

        let started = Utc::now();
        status.mark_running(started);
        let outcome = match run(cancel.clone()).await {
            Ok(outcome) => outcome,
            Err(error) => SchedulerRunOutcome {
                status: "failed".to_string(),
                run_id: None,
                error: Some(error),
            },
        };
        let finished = Utc::now();
        status.mark_finished(&outcome, finished);
        last_finished = Some(finished);

        if outcome.status == "cancelled" || is_cancelled(&cancel) {
            break;
        }
        if outcome.status == "failed" {
            warn!(
                error = outcome.error.as_deref().unwrap_or("unknown error"),
                "scheduled update failed; waiting for the next trigger"
            );
        }
    }
    status.set_next_run(None);
}

fn is_cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow()
}

async fn wait_or_cancel(cancel: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if is_cancelled(cancel) {
        return false;
    }
    tokio::select! {
        _ = sleep(delay) => true,
        changed = cancel.changed() => {
            if changed.is_err() {
                false
            } else {
                !is_cancelled(cancel)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::{TimeZone, Utc};

    use super::{
        SchedulerConfig, SchedulerRunOutcome, SchedulerStatus, next_run_at, run_scheduler,
    };
    use crate::config::UpdateMode;

    fn config(mode: UpdateMode) -> SchedulerConfig {
        SchedulerConfig {
            open_update: true,
            update_startup: false,
            mode,
            interval: None,
            update_times: Vec::new(),
            time_zone: chrono_tz::Asia::Shanghai,
        }
    }

    #[test]
    fn interval_is_measured_from_previous_finish() {
        let mut config = config(UpdateMode::Interval);
        config.interval = Some(std::time::Duration::from_secs(12 * 3600));
        let now = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
        let finished = Utc.with_ymd_and_hms(2026, 12, 30, 12, 34, 56).unwrap();
        assert_eq!(
            next_run_at(&config, now, Some(finished)),
            Some(Utc.with_ymd_and_hms(2026, 12, 31, 0, 34, 56).unwrap())
        );
        assert_eq!(
            next_run_at(&config, now, None),
            Some(Utc.with_ymd_and_hms(2026, 12, 31, 0, 0, 0).unwrap())
        );
    }

    #[test]
    fn time_mode_uses_time_zone_and_rolls_past_midnight() {
        let mut config = config(UpdateMode::Time);
        config.update_times = vec![
            chrono::NaiveTime::from_hms_opt(0, 15, 0).unwrap(),
            chrono::NaiveTime::from_hms_opt(23, 45, 0).unwrap(),
        ];
        // 23:30 Asia/Shanghai -> 23:45 local (15:45 UTC) is next.
        let now = Utc.with_ymd_and_hms(2026, 12, 30, 15, 30, 0).unwrap();
        assert_eq!(
            next_run_at(&config, now, None),
            Some(Utc.with_ymd_and_hms(2026, 12, 30, 15, 45, 0).unwrap())
        );
        // 23:50 local -> next day's 00:15 local (16:15 UTC).
        let now = Utc.with_ymd_and_hms(2026, 12, 30, 15, 50, 0).unwrap();
        assert_eq!(
            next_run_at(&config, now, None),
            Some(Utc.with_ymd_and_hms(2026, 12, 30, 16, 15, 0).unwrap())
        );
    }

    #[test]
    fn time_mode_respects_non_shanghai_zone_and_disabled_switches() {
        let mut config = config(UpdateMode::Time);
        config.time_zone = chrono_tz::UTC;
        config.update_times = vec![chrono::NaiveTime::from_hms_opt(2, 0, 0).unwrap()];
        let now = Utc.with_ymd_and_hms(2026, 12, 30, 3, 0, 0).unwrap();
        assert_eq!(
            next_run_at(&config, now, None),
            Some(Utc.with_ymd_and_hms(2026, 12, 31, 2, 0, 0).unwrap())
        );
        config.open_update = false;
        assert_eq!(next_run_at(&config, now, None), None);
    }

    #[tokio::test]
    async fn disabled_open_update_never_runs_the_injected_runner() {
        let mut config = config(UpdateMode::Interval);
        config.open_update = false;
        config.update_startup = true;
        config.interval = Some(std::time::Duration::from_millis(1));
        let status = SchedulerStatus::for_config(&config);
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_for_task = runs.clone();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        run_scheduler(config, status.clone(), cancel_rx, move |_rx| {
            let runs = runs_for_task.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(SchedulerRunOutcome {
                    status: "completed".to_string(),
                    run_id: None,
                    error: None,
                })
            }
        })
        .await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(!status.snapshot().enabled);
    }

    #[tokio::test]
    async fn startup_runs_immediately_and_interval_respects_short_sleep() {
        let mut config = config(UpdateMode::Interval);
        config.update_startup = true;
        config.interval = Some(std::time::Duration::from_millis(15));
        let status = SchedulerStatus::for_config(&config);
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_for_task = runs.clone();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_scheduler(
            config,
            status.clone(),
            cancel_rx,
            move |_rx| {
                let runs = runs_for_task.clone();
                async move {
                    let count = runs.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(SchedulerRunOutcome {
                        status: "completed".to_string(),
                        run_id: Some(format!("run-{count}")),
                        error: None,
                    })
                }
            },
        ));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while runs.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            runs.load(Ordering::SeqCst) >= 2,
            "startup and short interval should both run; got {}",
            runs.load(Ordering::SeqCst)
        );
        let _ = cancel_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), task).await;
        assert!(!status.snapshot().running);
    }
}
