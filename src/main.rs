#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod autostart;
mod cleanup;
mod config;
mod error;
mod hardware;
mod ip_public;
mod location;
mod logging;
mod paths;
mod retry;
mod state;

use std::{env, path::Path, time::Duration};

use tokio::{fs, time::sleep};
use tracing::{error, info, warn};

use api::{ActivationClient, ActivationFailure, DeviceRegistration, payload_debug_string};
use config::{APP_VERSION, AppConfig, DEBUG, SEND_IP_PUBLIC};
use error::{AppError, AppResult};
use hardware::collect_hardware_identity;
use location::BlockDecision;
use logging::LogBuffer;
use paths::AppPaths;
use state::{load_existing_or_new_state, now_utc, save_state_atomic};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliCommand {
    InstallStartup,
    RemoveStartup,
    ResetState,
}

#[derive(Debug, Clone, Copy, Default)]
struct RuntimeOptions {
    once: bool,
    print_payload: bool,
    dry_run: bool,
    self_delete_on_success: bool,
    command: Option<CliCommand>,
}

#[tokio::main]
async fn main() {
    let config = AppConfig::production();
    let paths = AppPaths::discover();
    let options = parse_options(env::args().skip(1));

    if let Some(command) = options.command {
        if let Err(error) = run_cli_command(command, &config, &paths).await {
            eprintln!("command failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    if options.dry_run {
        let log_buffer = LogBuffer::new();
        let http_client = match reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                eprintln!("dry-run failed: cannot build HTTP client: {error}");
                std::process::exit(1);
            }
        };
        match collect_device_registration_for_dry_run(&config, &log_buffer, &http_client).await {
            Ok(device) => println!("dry-run (no POST): {}", payload_debug_string(&device)),
            Err(error) => {
                eprintln!("dry-run failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    let log_buffer = LogBuffer::new();
    let _log_guard = match logging::init_logging(&paths.log_dir, &log_buffer) {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!("failed to initialize file logging: {error}");
            None
        }
    };

    if let Err(error) = run(config, paths, options, log_buffer).await {
        error!(%error, "activation agent failed");
        eprintln!("activation agent failed: {error}");
        std::process::exit(1);
    }
}

async fn run_cli_command(
    command: CliCommand,
    config: &AppConfig,
    paths: &AppPaths,
) -> AppResult<()> {
    match command {
        CliCommand::InstallStartup => {
            let executable = env::current_exe().map_err(|source| AppError::Io {
                path: "current executable".into(),
                source,
            })?;
            autostart::install_autostart(config.task_name, &executable)?;
            cleanup::grant_user_delete_permissions(&executable)?;
            println!("installed startup task `{}`", config.task_name);
        }
        CliCommand::RemoveStartup => {
            autostart::disable_autostart(config.task_name)?;
            println!("removed startup task `{}`", config.task_name);
        }
        CliCommand::ResetState => {
            reset_local_state(paths).await?;
            println!("reset local state at `{}`", paths.data_dir.display());
        }
    }
    Ok(())
}

async fn reset_local_state(paths: &AppPaths) -> AppResult<()> {
    remove_dir_if_exists(&paths.data_dir).await
}

async fn remove_dir_if_exists(path: &Path) -> AppResult<()> {
    match fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(AppError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

async fn remove_file_if_exists(path: &Path) -> AppResult<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(AppError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

async fn run(
    config: AppConfig,
    paths: AppPaths,
    options: RuntimeOptions,
    log_buffer: LogBuffer,
) -> AppResult<()> {
    info!(
        app_version = APP_VERSION,
        session_id = %log_buffer.session_id(),
        debug = DEBUG,
        send_logs = config::SEND_LOGS,
        send_ip_public = config::SEND_IP_PUBLIC,
        state = %paths.state_file.display(),
        log = %paths.log_file.display(),
        data_dir = %paths.data_dir.display(),
        "activation agent startup"
    );

    if DEBUG {
        run_with_state(config, paths, options, log_buffer).await
    } else {
        run_stateless(config, paths, options, log_buffer).await
    }
}

/// Production path persists only request-stage completion. The installation is
/// removed after the location-complete request succeeds.
async fn run_stateless(
    config: AppConfig,
    paths: AppPaths,
    options: RuntimeOptions,
    log_buffer: LogBuffer,
) -> AppResult<()> {
    let mut state = load_existing_or_new_state(&paths.state_file).await?;
    if state.activated {
        cleanup_autostart(&config).await?;
        schedule_app_removal_if_requested(options);
        return Ok(());
    }
    let client = ActivationClient::new(&config)?;
    let device =
        collect_device_registration_without_location(&config, &log_buffer, client.http_client())
            .await?;
    state.install_id = state::derive_install_id(&device.serial_number);
    if options.print_payload {
        println!("{}", payload_debug_string(&device));
    }

    let install_id = state.install_id;
    let early_request_id = state::derive_request_id(install_id, "without-location");
    let location_request_id = state::derive_request_id(install_id, "with-location");
    let mut attempt_count: u64 = state.attempt_count;

    if !state.initial_request_succeeded {
        loop {
            attempt_count = attempt_count.saturating_add(1);
            log_buffer.set_attempt(attempt_count);
            match client
                .activate(
                    early_request_id,
                    &device.clone().with_logs(log_buffer.snapshot_json()),
                )
                .await
            {
                Ok(_) => {
                    state.mark_initial_request_succeeded();
                    save_state_atomic(&paths.state_file, &state).await?;
                    break;
                }
                Err(ActivationFailure::Fatal(reason)) => {
                    return Err(AppError::FatalActivation(reason));
                }
                Err(ActivationFailure::Retryable {
                    retry_after,
                    reason,
                }) => {
                    warn!(%reason, attempt = attempt_count, "location-free registration retryable failure");
                    if options.once || !config.retry_forever {
                        return Ok(());
                    }
                    sleep_with_log(
                        retry_after.unwrap_or_else(|| retry::backoff_delay(&config, attempt_count)),
                    )
                    .await;
                }
            }
        }
    } else {
        info!(install_id = %state.install_id, "location-free registration already succeeded; skipping request");
    }

    let device = collect_device_registration_with_location(&config, &log_buffer, device).await?;
    loop {
        attempt_count = attempt_count.saturating_add(1);
        log_buffer.set_attempt(attempt_count);
        info!(install_id = %install_id, attempt = attempt_count, "location registration attempt");
        let device = device.clone().with_logs(log_buffer.snapshot_json());
        match client.activate(location_request_id, &device).await {
            Ok(_) => {
                info!(%install_id, attempt = attempt_count, "registration succeeded");
                if let Err(error) = remove_file_if_exists(&paths.state_file).await {
                    warn!(%error, "failed to remove activation state after success");
                }
                cleanup_autostart(&config).await?;
                schedule_app_removal_if_requested(options);
                return Ok(());
            }
            Err(ActivationFailure::Fatal(reason)) => {
                return Err(AppError::FatalActivation(reason));
            }
            Err(ActivationFailure::Retryable {
                retry_after,
                reason,
            }) => {
                warn!(%reason, attempt = attempt_count, "registration retryable failure");
                if options.once || !config.retry_forever {
                    return Ok(());
                }
                sleep_with_log(
                    retry_after.unwrap_or_else(|| retry::backoff_delay(&config, attempt_count)),
                )
                .await;
            }
        }
    }
}

/// Debug path: durable JSON state with install id and attempt counters.
async fn run_with_state(
    config: AppConfig,
    paths: AppPaths,
    options: RuntimeOptions,
    log_buffer: LogBuffer,
) -> AppResult<()> {
    let mut state = load_existing_or_new_state(&paths.state_file).await?;
    info!(
        install_id = %state.install_id,
        activated = state.activated,
        attempts = state.attempt_count,
        "state loaded"
    );

    if state.activated {
        cleanup_autostart(&config).await?;
        schedule_app_removal_if_requested(options);
        return Ok(());
    }

    let client = ActivationClient::new(&config)?;
    let device =
        collect_device_registration_without_location(&config, &log_buffer, client.http_client())
            .await?;
    if options.print_payload {
        let payload = payload_debug_string(&device);
        println!("{payload}");
        info!(%payload, "activation payload");
    }

    let early_request_id = state::derive_request_id(state.install_id, "without-location");
    let location_request_id = state::derive_request_id(state.install_id, "with-location");
    if !state.initial_request_succeeded {
        loop {
            state.record_attempt(now_utc());
            log_buffer.set_attempt(state.attempt_count);
            match client
                .activate(
                    early_request_id,
                    &device.clone().with_logs(log_buffer.snapshot_json()),
                )
                .await
            {
                Ok(_) => {
                    state.mark_initial_request_succeeded();
                    save_state_atomic(&paths.state_file, &state).await?;
                    break;
                }
                Err(ActivationFailure::Fatal(reason)) => {
                    return Err(AppError::FatalActivation(reason));
                }
                Err(ActivationFailure::Retryable {
                    retry_after,
                    reason,
                }) => {
                    warn!(%reason, attempt = state.attempt_count, "location-free registration retryable failure");
                    if options.once || !config.retry_forever {
                        return Ok(());
                    }
                    sleep_with_log(
                        retry_after
                            .unwrap_or_else(|| retry::backoff_delay(&config, state.attempt_count)),
                    )
                    .await;
                }
            }
        }
    } else {
        info!(install_id = %state.install_id, "location-free registration already succeeded; skipping request");
    }
    let device = collect_device_registration_with_location(&config, &log_buffer, device).await?;

    loop {
        state.record_attempt(now_utc());
        log_buffer.set_attempt(state.attempt_count);
        info!(
            install_id = %state.install_id,
            attempt = state.attempt_count,
            "activation attempt"
        );
        let device = device.clone().with_logs(log_buffer.snapshot_json());

        match client.activate(location_request_id, &device).await {
            Ok(_) => {
                state.mark_activated(state.install_id.to_string());
                save_state_atomic(&paths.state_file, &state).await?;
                info!(
                    activation_id = ?state.activation_id,
                    attempt = state.attempt_count,
                    "registration succeeded"
                );
                cleanup_autostart(&config).await?;
                schedule_app_removal_if_requested(options);
                return Ok(());
            }
            Err(ActivationFailure::Fatal(reason)) => {
                return Err(AppError::FatalActivation(reason));
            }
            Err(ActivationFailure::Retryable {
                reason,
                retry_after,
            }) => {
                warn!(
                    %reason,
                    attempt = state.attempt_count,
                    "registration retryable failure"
                );
                if options.once || !config.retry_forever {
                    return Ok(());
                }
                let delay = retry_after
                    .unwrap_or_else(|| retry::backoff_delay(&config, state.attempt_count));
                sleep_with_log(delay).await;
            }
        }
    }
}

/// Location is required for the second request. The first request is sent
/// before waiting here, so unavailable geolocation cannot hold all data.
async fn wait_for_usable_location(config: &AppConfig) -> location::LocationSnapshot {
    let mut forced = false;
    loop {
        if !forced {
            let warnings = location::ensure_location_enabled();
            for warning in warnings {
                warn!(%warning, "failed to force-enable geolocation");
            }
            forced = true;
        }

        let location = location::get_location(config.geolocation_timeout).await;
        match usable_location_decision(config, &location) {
            BlockDecision::Clear => {
                info!(
                    latitude = location.latitude,
                    longitude = location.longitude,
                    "location acquired; proceeding with activation"
                );
                return location;
            }
            BlockDecision::Blocked => {
                info!(
                    latitude = location.latitude,
                    longitude = location.longitude,
                    "inside block zone; activation POST suppressed"
                );
            }
            BlockDecision::Unknown => {
                warn!(
                    access_status = %location.access_status,
                    "location required but unavailable; activation POST suppressed"
                );
            }
        }
        sleep_with_log(config.block_zone_poll_interval).await;
    }
}

/// Clear only when coordinates exist and the device is outside the block zone.
/// Blocked means a real fix inside the zone; Unknown means no usable fix.
fn usable_location_decision(
    config: &AppConfig,
    location: &location::LocationSnapshot,
) -> BlockDecision {
    match location.point() {
        Some(_) => config
            .block_zone
            .map_or(BlockDecision::Clear, |zone| zone.evaluate(location)),
        None => BlockDecision::Unknown,
    }
}

async fn collect_device_registration_without_location(
    config: &AppConfig,
    log_buffer: &LogBuffer,
    http_client: &reqwest::Client,
) -> AppResult<DeviceRegistration> {
    let hardware = collect_hardware_identity()?;
    let serial_number = hardware.serial_number().ok_or_else(|| {
        AppError::FatalActivation("no usable hardware serial number found".to_owned())
    })?;
    let ip_public = resolve_public_ip(config, http_client).await;
    info!(
        app_version = APP_VERSION,
        has_identifier = hardware.has_identifier(),
        serial_number,
        ip_public = ?ip_public,
        "device identity collected"
    );
    Ok(DeviceRegistration {
        serial_number: serial_number.to_owned(),
        app_version: APP_VERSION.to_owned(),
        latitude: None,
        longitude: None,
        accuracy_meters: None,
        ip_public,
        logs: log_buffer.snapshot_json(),
    })
}

async fn collect_device_registration_with_location(
    config: &AppConfig,
    log_buffer: &LogBuffer,
    mut device: DeviceRegistration,
) -> AppResult<DeviceRegistration> {
    let location = wait_for_usable_location(config).await;
    device.latitude = location.latitude;
    device.longitude = location.longitude;
    device.accuracy_meters = location.accuracy_meters;
    device.logs = log_buffer.snapshot_json();
    Ok(device)
}

/// Resolve the public IP only when the feature flag is enabled, so disabled
/// builds make no third-party network call at all.
async fn resolve_public_ip(config: &AppConfig, http_client: &reqwest::Client) -> Option<String> {
    if !SEND_IP_PUBLIC {
        return None;
    }
    ip_public::fetch_public_ip(http_client, config.public_ip_timeout, config.public_ip_url).await
}

/// Dry-run payload collection: force-enables geolocation and takes a single
/// fix so QC can inspect the payload without waiting on an unavailable fix.
async fn collect_device_registration_for_dry_run(
    config: &AppConfig,
    log_buffer: &LogBuffer,
    http_client: &reqwest::Client,
) -> AppResult<DeviceRegistration> {
    for warning in location::ensure_location_enabled() {
        warn!(%warning, "failed to force-enable geolocation");
    }

    let hardware = collect_hardware_identity()?;
    let serial_number = hardware.serial_number().ok_or_else(|| {
        AppError::FatalActivation("no usable hardware serial number found".to_owned())
    })?;
    let location = location::get_location(config.geolocation_timeout).await;
    let ip_public = resolve_public_ip(config, http_client).await;
    Ok(DeviceRegistration {
        serial_number: serial_number.to_owned(),
        app_version: APP_VERSION.to_owned(),
        latitude: location.latitude,
        longitude: location.longitude,
        accuracy_meters: location.accuracy_meters,
        ip_public,
        logs: log_buffer.snapshot_json(),
    })
}

async fn cleanup_autostart(config: &AppConfig) -> AppResult<()> {
    match autostart::disable_autostart(config.task_name) {
        Ok(()) => {
            info!(task = config.task_name, "autostart disabled");
            Ok(())
        }
        Err(error) => {
            warn!(%error, task = config.task_name, "autostart cleanup failed");
            Err(error)
        }
    }
}

fn schedule_app_removal_if_requested(options: RuntimeOptions) {
    if !options.self_delete_on_success {
        return;
    }

    match env::current_exe() {
        Ok(executable) => cleanup::schedule_app_removal(&executable),
        Err(error) => {
            warn!(%error, "cannot schedule application removal: current executable unavailable");
        }
    }
}

async fn sleep_with_log(delay: Duration) {
    info!(seconds = delay.as_secs(), "sleeping before retry");
    sleep(delay).await;
}

fn parse_options(args: impl IntoIterator<Item = String>) -> RuntimeOptions {
    let mut options = RuntimeOptions::default();
    for arg in args {
        match arg.as_str() {
            "--once" => options.once = true,
            "--print-payload" => options.print_payload = true,
            "--dry-run" => options.dry_run = true,
            "--self-delete-on-success" => options.self_delete_on_success = true,
            "--install-startup" => options.command = Some(CliCommand::InstallStartup),
            "--remove-startup" => options.command = Some(CliCommand::RemoveStartup),
            "--reset-state" => options.command = Some(CliCommand::ResetState),
            _ => {}
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_options_should_enable_once_and_print_payload() {
        let options = parse_options(["--once".to_owned(), "--print-payload".to_owned()]);

        assert!(options.once);
        assert!(options.print_payload);
    }

    #[test]
    fn parse_options_should_enable_dry_run() {
        let options = parse_options(["--dry-run".to_owned()]);

        assert!(options.dry_run);
    }

    #[test]
    fn parse_options_should_enable_self_delete_on_success() {
        let options = parse_options(["--self-delete-on-success".to_owned()]);

        assert!(options.self_delete_on_success);
    }

    #[test]
    fn parse_options_should_enable_install_startup_command() {
        let options = parse_options(["--install-startup".to_owned()]);

        assert_eq!(options.command, Some(CliCommand::InstallStartup));
    }

    #[test]
    fn parse_options_should_enable_reset_state_command() {
        let options = parse_options(["--reset-state".to_owned()]);

        assert_eq!(options.command, Some(CliCommand::ResetState));
    }

    #[tokio::test]
    async fn remove_file_if_exists_should_remove_state_and_ignore_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activation_state.json");
        tokio::fs::write(&path, b"{}").await.unwrap();

        remove_file_if_exists(&path).await.unwrap();
        assert!(!path.exists());

        remove_file_if_exists(&path).await.unwrap();
    }

    fn snapshot(latitude: Option<f64>, longitude: Option<f64>) -> location::LocationSnapshot {
        location::LocationSnapshot {
            access_status: "Allowed".to_owned(),
            latitude,
            longitude,
            accuracy_meters: Some(10.0),
            timestamp_utc: None,
            error: None,
        }
    }

    #[test]
    fn usable_location_decision_should_be_unknown_without_coordinates() {
        let config = AppConfig::production();

        assert_eq!(
            usable_location_decision(&config, &snapshot(None, None)),
            BlockDecision::Unknown
        );
    }

    #[test]
    fn usable_location_decision_should_be_clear_with_coordinates_and_no_zone() {
        let config = AppConfig::production();

        assert_eq!(
            usable_location_decision(&config, &snapshot(Some(-6.914_744), Some(107.609_81))),
            BlockDecision::Clear
        );
    }
}
