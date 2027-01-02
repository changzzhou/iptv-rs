//! iptv-rs M2 relay command-line entry point.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use tokio::sync::watch;
use tracing::{info, warn};

use iptv_rs::app::{AppState, bind_listener, serve_with_shutdown, shutdown_signal};
use iptv_rs::catalog::Catalog;
use iptv_rs::catalog::probe::probe_catalog;
use iptv_rs::compat::ids::stable_result_id;
use iptv_rs::config::{CliOverrides, Settings, TranscodeMode};
use iptv_rs::generation;
use iptv_rs::identity::AmbiguousLegacyPolicy;
use iptv_rs::observability::logs::init_logging;
use iptv_rs::scheduler::{SchedulerConfig, SchedulerRunOutcome, SchedulerStatus, run_scheduler};
use iptv_rs::update::{self, SpeedTestMode, UpdateCliOverrides};

#[derive(Debug, Parser)]
#[command(
    name = "iptv-rs",
    version,
    about = "Rust relay core for iptv-api: per-channel actors, hold-back and source failover"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the HTTP relay server.
    Serve(Box<ServeArgs>),
    /// Run one subscription update, speed test and result generation cycle.
    Update(UpdateArgs),
    /// Validate configuration, catalog files and ffmpeg availability.
    CheckConfig(CheckConfigArgs),
    /// Print stable_result_id values for a URL or a loaded catalog.
    DumpIds(DumpIdsArgs),
    /// Force the committed generation pointer to an earlier committed generation.
    Rollback(RollbackArgs),
    /// Re-mirror top-level compatibility outputs from the committed generation.
    RepairMirrors(RepairMirrorsArgs),
}

#[derive(Debug, Clone, Args)]
struct CommonArgs {
    /// Directory containing result.txt, hls.txt and static outputs.
    #[arg(long)]
    output_dir: PathBuf,
    /// Optional directory containing legacy INI files and iptv-rs.toml.
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// Optional JSON candidates file used instead of result.txt/hls.txt.
    #[arg(long)]
    candidates: Option<PathBuf>,
    /// Override the runtime HLS directory (defaults to a unique temp dir).
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct ServeArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// HTTP listen address.
    #[arg(long, default_value = "0.0.0.0:28001")]
    listen: std::net::SocketAddr,
    /// Public base URL used to rewrite http://home.lan:28000 in served files.
    #[arg(long)]
    public_url: Option<String>,
    /// Target segment length in seconds.
    #[arg(long)]
    segment_seconds: Option<f64>,
    /// Publication delay behind the newest completed segment.
    #[arg(long)]
    holdback_seconds: Option<f64>,
    /// Number of startup segments required before the first playlist.
    #[arg(long)]
    startup_min_segments: Option<usize>,
    /// HLS playlist sliding window in seconds.
    #[arg(long, alias = "playlist-window")]
    playlist_window_seconds: Option<f64>,
    /// Idle stop timeout in seconds.
    #[arg(long)]
    idle_seconds: Option<f64>,
    /// Maximum active and starting producers.
    #[arg(long)]
    max_streams: Option<usize>,
    /// Soft-switch cooldown in seconds.
    #[arg(long)]
    switch_cooldown_seconds: Option<f64>,
    /// Maximum automatic switches in the rolling window.
    #[arg(long)]
    max_auto_switches: Option<usize>,
    /// Rolling window for the automatic switch cap.
    #[arg(long)]
    auto_switch_window_seconds: Option<f64>,
    /// Hard timeout for the first segment.
    #[arg(long)]
    first_segment_timeout_seconds: Option<f64>,
    /// Hard timeout without any media progress.
    #[arg(long)]
    stall_timeout_seconds: Option<f64>,
    /// Warmup grace before soft health decisions.
    #[arg(long)]
    warmup_seconds: Option<f64>,
    /// Health score sliding window.
    #[arg(long)]
    health_window_seconds: Option<f64>,
    /// Grace time before an evicted segment file is removed.
    #[arg(long)]
    segment_retention_seconds: Option<f64>,
    /// Video profile: auto, copy or normalize.
    #[arg(long)]
    transcode_mode: Option<TranscodeMode>,
    /// Enable QSV hardware decode/convert when Linux smoke tests pass.
    #[arg(long, conflicts_with = "no_qsv_hw_decode")]
    qsv_hw_decode: bool,
    /// Disable QSV hardware decode; keep CPU decode + QSV encode when available.
    #[arg(long, conflicts_with = "qsv_hw_decode")]
    no_qsv_hw_decode: bool,
    /// ffmpeg executable path.
    #[arg(long)]
    ffmpeg: Option<PathBuf>,
    /// ffprobe executable path.
    #[arg(long)]
    ffprobe: Option<PathBuf>,
    /// Ask ffmpeg to read inputs at native rate.
    #[arg(long, conflicts_with = "no_realtime")]
    input_realtime: bool,
    /// Disable ffmpeg -re for test sources that already self-pace.
    #[arg(long, conflicts_with = "input_realtime")]
    no_realtime: bool,
    /// Producer manifest polling interval.
    #[arg(long)]
    poll_interval_ms: Option<u64>,
    /// Maximum wait for the first publishable playlist.
    #[arg(long)]
    startup_timeout_seconds: Option<f64>,
    /// Run one full update before loading the catalog and starting the relay.
    #[arg(long)]
    update_on_start: bool,
    /// Resolution policy for ambiguous legacy identifiers: first or reject.
    #[arg(long, value_enum)]
    ambiguous_legacy_policy: Option<AmbiguousLegacyPolicy>,
    /// Explicit restricted secret store path (defaults to the generation hint).
    #[arg(long, alias = "secret-store-path")]
    secret_store: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct CheckConfigArgs {
    /// Directory containing result.txt, hls.txt and static outputs.
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// Optional directory containing legacy INI files and iptv-rs.toml.
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// Optional JSON candidates file used instead of result.txt/hls.txt.
    #[arg(long)]
    candidates: Option<PathBuf>,
    /// Override the runtime HLS directory (defaults to a unique temp dir).
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    #[arg(long, default_value = "0.0.0.0:28001")]
    listen: std::net::SocketAddr,
    #[arg(long)]
    public_url: Option<String>,
    /// Fetch and parse every configured source playlist.
    #[arg(long)]
    probe: bool,
    /// Print the summary as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DumpIdsArgs {
    /// Compute one stable_result_id and print it.
    #[arg(long)]
    url: Option<String>,
    /// Header in `Name: value` form (repeatable, used with --url).
    #[arg(long = "header", value_name = "NAME:VALUE")]
    headers: Vec<String>,
    /// Catalog directory when dumping all candidates.
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// Candidates JSON file when dumping all candidates.
    #[arg(long)]
    candidates: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RollbackArgs {
    /// Directory containing current.json and generations/.
    #[arg(long)]
    output_dir: PathBuf,
    /// Target committed generation run id to restore.
    #[arg(long)]
    run_id: String,
    /// Runtime directory hosting the restricted secret store.
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    /// Print the outcome as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct RepairMirrorsArgs {
    /// Directory containing current.json and generations/.
    #[arg(long)]
    output_dir: PathBuf,
    /// Runtime directory hosting the restricted secret store.
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    /// Print the outcome as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct UpdateArgs {
    /// Directory containing config.ini, user_config.ini and source lists.
    #[arg(long)]
    config_dir: PathBuf,
    /// Directory where result files, logs and run_state are written atomically.
    #[arg(long)]
    output_dir: PathBuf,
    /// Override speed_test_mode: full, quick or manual.
    #[arg(long, value_enum)]
    mode: Option<SpeedTestMode>,
    /// Maximum concurrent subscription fetches and speed tests.
    #[arg(long)]
    concurrency: Option<usize>,
    /// Only process template channels matching this glob (supports * and ?).
    #[arg(long)]
    channels: Option<String>,
    /// Run the whole pipeline but do not write any output files.
    #[arg(long)]
    dry_run: bool,
}

#[tokio::main]
async fn main() {
    init_logging();
    if let Err(error) = run().await {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve(args) => run_serve(*args).await,
        Command::Update(args) => run_update_command(args).await,
        Command::CheckConfig(args) => run_check_config(args).await,
        Command::DumpIds(args) => run_dump_ids(args),
        Command::Rollback(args) => run_rollback_command(args),
        Command::RepairMirrors(args) => run_repair_mirrors_command(args),
    }
}

async fn run_serve(args: ServeArgs) -> Result<()> {
    let overrides = SettingsOverrides::from_serve(&args);
    let settings = Settings::load(overrides)?;
    if args.update_on_start {
        let config_dir = settings
            .config_dir
            .as_deref()
            .context("--update-on-start requires --config-dir")?;
        info!(
            config_dir = %config_dir.display(),
            output_dir = %settings.output_dir.display(),
            "running one-shot update before starting relay"
        );
        update::run_update(
            config_dir,
            &settings.output_dir,
            UpdateCliOverrides {
                mode: Some(SpeedTestMode::Full),
                public_url: settings.public_url.clone(),
                ..UpdateCliOverrides::default()
            },
        )
        .await?;
    }
    verify_ffmpeg(&settings.ffmpeg_path).await?;
    let catalog = Catalog::load_with_options(
        &settings.output_dir,
        settings.candidates_file.as_deref(),
        settings.catalog_load_options(),
    )?;
    if catalog.is_empty() {
        warn!(
            output_dir = %settings.output_dir.display(),
            "catalog is empty; the server will start but every /hls channel will return 404"
        );
    }

    let listen = settings.listen;
    let output_dir = settings.output_dir.clone();
    let max_streams = settings.max_streams;
    let catalog_channels = catalog.channels().len();
    let catalog_candidates = catalog.candidate_count();
    let listener = bind_listener(listen).await?;
    let state = AppState::new(settings, catalog).await?;
    info!(
        %listen,
        output_dir = %output_dir.display(),
        channels = catalog_channels,
        candidates = catalog_candidates,
        max_streams,
        runtime_dir = %state.registry.runtime_dir().display(),
        "iptv-rs relay listening"
    );

    let mut scheduler_config = SchedulerConfig::from_settings(state.registry.settings());
    if args.update_on_start {
        scheduler_config.update_startup = false;
    }
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let scheduler_handle = spawn_scheduler_task(
        scheduler_config,
        state.scheduler.clone(),
        state.registry.clone(),
        cancel_rx,
    );

    let shutdown_cancel = cancel_tx.clone();
    let serve_result = serve_with_shutdown(listener, state.clone(), async move {
        shutdown_signal().await;
        let _ = shutdown_cancel.send(true);
    })
    .await;
    let _ = cancel_tx.send(true);
    state.shutdown().await;
    if let Some(handle) = scheduler_handle {
        match tokio::time::timeout(std::time::Duration::from_secs(5), handle).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "scheduler task failed"),
            Err(_) => warn!("timed out waiting for scheduler shutdown"),
        }
    }
    serve_result
}

fn spawn_scheduler_task(
    config: SchedulerConfig,
    status: SchedulerStatus,
    registry: iptv_rs::hls::Registry,
    cancel: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !config.open_update {
        return None;
    }
    if !config.update_startup && !config.has_recurring_schedule() {
        return None;
    }
    let settings = registry.settings();
    let Some(config_dir) = settings.config_dir.clone() else {
        let mut disabled = config;
        disabled.open_update = false;
        status.update_config(&disabled);
        warn!(
            update_startup = disabled.update_startup,
            "update scheduler is disabled because --config-dir was not provided"
        );
        return None;
    };
    let output_dir = settings.output_dir.clone();
    let public_url = settings.public_url.clone();
    let outcome_status = status.clone();
    Some(tokio::spawn(async move {
        run_scheduler(config, status, cancel, move |cancel| {
            let config_dir = config_dir.clone();
            let output_dir = output_dir.clone();
            let public_url = public_url.clone();
            let registry = registry.clone();
            let outcome_status = outcome_status.clone();
            async move {
                let overrides = UpdateCliOverrides {
                    public_url,
                    ..UpdateCliOverrides::default()
                };
                match update::run_update_cancellable(&config_dir, &output_dir, overrides, cancel)
                    .await
                {
                    Ok(Some(report)) => {
                        let outcome = SchedulerRunOutcome::from_report(&report);
                        // Mark the scheduler finished before the potentially
                        // slow generation/catalog reload so /api/update/status
                        // never observes run_state=completed with an older
                        // scheduler snapshot.
                        outcome_status.mark_finished(&outcome, chrono::Utc::now());
                        if let Err(error) = registry.reload_if_changed().await {
                            warn!(%error, "failed to reload catalog after scheduled update");
                        }
                        Ok(outcome)
                    }
                    Ok(None) => Ok(SchedulerRunOutcome {
                        status: "cancelled".to_string(),
                        run_id: None,
                        error: None,
                    }),
                    Err(error) => Err(format!("{error:#}")),
                }
            }
        })
        .await;
    }))
}

async fn run_update_command(args: UpdateArgs) -> Result<()> {
    let report = update::run_update(
        &args.config_dir,
        &args.output_dir,
        UpdateCliOverrides {
            mode: args.mode,
            concurrency: args.concurrency,
            channels: args.channels,
            dry_run: args.dry_run,
            public_url: None,
        },
    )
    .await?;
    let prefix = if report.dry_run { "dry-run" } else { "update" };
    println!(
        "{prefix} {}: channels={} urls={} hls_urls={} unmatched={} sources={}",
        report.run_id,
        report.summary.channels,
        report.summary.urls,
        report.summary.hls_urls,
        report.unmatched,
        report.subscription_sources
    );
    Ok(())
}

fn run_rollback_command(args: RollbackArgs) -> Result<()> {
    let outcome = generation::rollback_to_generation_with_runtime_dir(
        &args.output_dir,
        &args.run_id,
        args.runtime_dir.as_deref(),
    )?;
    print_mirror_outcome("rollback", &outcome, args.json)
}

fn run_repair_mirrors_command(args: RepairMirrorsArgs) -> Result<()> {
    let outcome =
        generation::repair_mirrors_with_runtime_dir(&args.output_dir, args.runtime_dir.as_deref())?;
    print_mirror_outcome("repair-mirrors", &outcome, args.json)
}

fn print_mirror_outcome(
    command: &str,
    outcome: &generation::RollbackOutcome,
    as_json: bool,
) -> Result<()> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "command": command,
                "run_id": outcome.run_id,
                "previous_run_id": outcome.previous_run_id,
                "pointer_switched": outcome.pointer_switched,
                "mirrored_files": outcome.mirrored_files,
                "reload_marker": outcome.reload_marker,
            }))?
        );
    } else {
        println!(
            "{command} {}: mirrored={} pointer_switched={} previous={}",
            outcome.run_id,
            outcome.mirrored_files.len(),
            outcome.pointer_switched,
            outcome.previous_run_id.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

async fn run_check_config(args: CheckConfigArgs) -> Result<()> {
    let overrides = SettingsOverrides::from_check(&args);
    let settings = Settings::load(overrides)?;
    verify_ffmpeg(&settings.ffmpeg_path).await?;
    let catalog = Catalog::load_with_options(
        &settings.output_dir,
        settings.candidates_file.as_deref(),
        settings.catalog_load_options(),
    )?;

    let summary = json!({
        "listen": settings.listen.to_string(),
        "output_dir": settings.output_dir,
        "config_dir": settings.config_dir,
        "public_url": settings.public_url,
        "channels": catalog.channels().len(),
        "candidates": catalog.candidate_count(),
        "max_streams": settings.max_streams,
        "idle_seconds": settings.idle_seconds,
        "segment_seconds": settings.segment_seconds,
        "holdback_seconds": settings.holdback_seconds,
        "startup_min_segments": settings.startup_min_segments,
        "playlist_window_seconds": settings.playlist_window_seconds,
        "transcode_mode": settings.transcode_mode.to_string(),
        "ffmpeg": settings.ffmpeg_path,
    });

    if args.probe {
        let probes = probe_catalog(&catalog).await;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "config": summary, "probes": probes }))?
            );
        } else {
            print_settings_summary(&settings, &catalog);
            for probe in &probes {
                println!(
                    "PROBE\t{}\t{}\t{}\t{}",
                    probe.channel,
                    probe.id,
                    probe.playlist_kind.as_deref().unwrap_or("error"),
                    probe.error.as_deref().unwrap_or("ok")
                );
            }
        }
    } else if args.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print_settings_summary(&settings, &catalog);
    }
    Ok(())
}

fn print_settings_summary(settings: &Settings, catalog: &Catalog) {
    println!("listen: {}", settings.listen);
    println!("output_dir: {}", settings.output_dir.display());
    println!(
        "config_dir: {}",
        settings
            .config_dir
            .as_ref()
            .map_or_else(|| "-".to_string(), |path| path.display().to_string())
    );
    println!(
        "public_url: {}",
        settings.public_url.as_deref().unwrap_or("-")
    );
    println!("channels: {}", catalog.channels().len());
    println!("candidates: {}", catalog.candidate_count());
    println!("max_streams: {}", settings.max_streams);
    println!("idle_seconds: {}", settings.idle_seconds);
    println!(
        "hls: segment={}s holdback={}s startup={} window={}s",
        settings.segment_seconds,
        settings.holdback_seconds,
        settings.startup_min_segments,
        settings.playlist_window_seconds
    );
    println!("transcode_mode: {}", settings.transcode_mode);
    println!("qsv_hw_decode: {}", settings.qsv_hw_decode);
    println!("ffmpeg: {}", settings.ffmpeg_path.display());
}

fn run_dump_ids(args: DumpIdsArgs) -> Result<()> {
    if let Some(url) = args.url {
        let headers = args
            .headers
            .into_iter()
            .map(|header| {
                let (key, value) = header
                    .split_once(':')
                    .or_else(|| header.split_once('='))
                    .with_context(|| format!("header must be NAME:VALUE, got {header:?}"))?;
                Ok((key.to_string(), Some(value.to_string())))
            })
            .collect::<Result<Vec<_>>>()?;
        println!("{}", stable_result_id(&url, headers));
        return Ok(());
    }

    let output_dir = args.output_dir.unwrap_or_else(|| PathBuf::from("output"));
    let catalog = Catalog::load(&output_dir, args.candidates.as_deref())?;
    for channel in catalog.channels() {
        for candidate in &channel.candidates {
            println!(
                "{}\t{}\t{}",
                channel.key,
                candidate.id,
                iptv_rs::secrets::display_url(&candidate.url)
            );
        }
    }
    Ok(())
}

async fn verify_ffmpeg(ffmpeg_path: &Path) -> Result<()> {
    let output = tokio::process::Command::new(ffmpeg_path)
        .arg("-version")
        .output()
        .await
        .with_context(|| format!("failed to execute ffmpeg at {}", ffmpeg_path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ffmpeg at {} failed -version: {}",
            ffmpeg_path.display(),
            stderr.trim()
        );
    }
    Ok(())
}

struct SettingsOverrides;

impl SettingsOverrides {
    fn from_serve(args: &ServeArgs) -> CliOverrides {
        CliOverrides {
            config_dir: args.common.config_dir.clone(),
            output_dir: Some(args.common.output_dir.clone()),
            candidates_file: args.common.candidates.clone(),
            runtime_dir: args.common.runtime_dir.clone(),
            listen: Some(args.listen),
            public_url: args.public_url.clone(),
            segment_seconds: args.segment_seconds,
            holdback_seconds: args.holdback_seconds,
            startup_min_segments: args.startup_min_segments,
            playlist_window_seconds: args.playlist_window_seconds,
            idle_seconds: args.idle_seconds,
            max_streams: args.max_streams,
            switch_cooldown_seconds: args.switch_cooldown_seconds,
            max_auto_switches: args.max_auto_switches,
            auto_switch_window_seconds: args.auto_switch_window_seconds,
            first_segment_timeout_seconds: args.first_segment_timeout_seconds,
            stall_timeout_seconds: args.stall_timeout_seconds,
            warmup_seconds: args.warmup_seconds,
            health_window_seconds: args.health_window_seconds,
            segment_retention_seconds: args.segment_retention_seconds,
            transcode_mode: args.transcode_mode,
            qsv_hw_decode: if args.qsv_hw_decode {
                Some(true)
            } else if args.no_qsv_hw_decode {
                Some(false)
            } else {
                None
            },
            ffmpeg_path: args.ffmpeg.clone(),
            ffprobe_path: args.ffprobe.clone(),
            input_realtime: if args.input_realtime {
                Some(true)
            } else if args.no_realtime {
                Some(false)
            } else {
                None
            },
            poll_interval_ms: args.poll_interval_ms,
            startup_timeout_seconds: args.startup_timeout_seconds,
            ambiguous_legacy_policy: args.ambiguous_legacy_policy,
            secret_store_path: args.secret_store.clone(),
        }
    }

    fn from_check(args: &CheckConfigArgs) -> CliOverrides {
        CliOverrides {
            config_dir: args.config_dir.clone(),
            output_dir: args.output_dir.clone(),
            candidates_file: args.candidates.clone(),
            runtime_dir: args.runtime_dir.clone(),
            listen: Some(args.listen),
            public_url: args.public_url.clone(),
            ..CliOverrides::default()
        }
    }
}
