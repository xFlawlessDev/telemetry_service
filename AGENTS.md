# Memory

## Project Overview
See @README.md for project overview and @package.json for available npm/pnpm commands for this project.

## Code Style Guidelines
- Use descriptive variable names
- Follow existing patterns in the codebase
- Extract complex conditions into meaningful boolean variables

## Architecture Notes

### Staged activation requests
Production sends two requests. The first carries identity and `app_version`
with `latitude`, `longitude`, and `accuracy_meters` as `null`, so it needs only
connectivity. Its success is saved to `initial_request_succeeded` in
`%ProgramData%\TelemetryService\activation_state.json` before the agent waits for
coordinates, so a restart resumes at location acquisition instead of repeating
the first request. The second request carries the coordinates after the device
leaves any block zone. Each stage has its own stable `Idempotency-Key`.

After the second request succeeds the agent deletes the state file and the
startup task, so no activation state is left on disk. A failed deletion is
logged and does not undo the successful activation. Debug mode keeps the state
file because its random `install_id` and `activated` marker drive troubleshooting
runs.

### Geolocation is a hard requirement
The location-complete POST is only sent once real Windows geolocation coordinates exist
and the device is outside any configured block zone. `wait_for_usable_location`
in `src/main.rs` force-enables geolocation first (`ensure_location_enabled` in
`src/location.rs` writes the HKLM consent store `Value=Allow` and starts the
`lfsvc` service), then polls until a fix is available. Devices without a usable
fix never send the second request; the loop retries forever by design.

This is why the Scheduled Task principal now uses `TASK_RUNLEVEL_HIGHEST`
(`src/autostart.rs`): forcing the HKLM consent value and the system service
needs an elevated token, and it must happen silently without a UAC prompt.

### Activation log payload
Production writes no log files. `src/logging.rs` keeps an in-memory ring buffer
of structured tracing events (last `MAX_LOG_RECORDS`, currently 200) and ships
them in the `logs` multipart field as a JSON array. The buffer is snapshotted
right before each POST so retries carry previous attempt logs. Debug mode also
writes the same events to `activation.log`.

Every record is self-contained for production tracing and carries
`app_version` (from `CARGO_PKG_VERSION`), `session_id` (one random id per process
run, so records can be grouped), and `attempt` (the activation attempt in
flight, `0` before the first POST). `src/main.rs` calls `log_buffer.set_attempt`
before each POST so the retry warning for a failed attempt carries that attempt's
number.

### Payload fields
`DeviceRegistration` always posts `serial_number`, `app_version`, `latitude`,
`longitude`, and `accuracy_meters`. `app_version` comes from
`CARGO_PKG_VERSION`, so it always matches the released build.

`ip_public` and `logs` are build-time feature flags (`TELEMETRY_SEND_IP_PUBLIC`,
`TELEMETRY_SEND_LOGS` in `src/config.rs`), both **enabled by default**. Set
either to `0` (also `false`/`no`/`off`) to omit the field from the multipart
form; disabling `ip_public` also skips its lookup entirely so no third-party
network call happens. When enabled, `ip_public` resolves in `src/ip_public.rs`
(endpoint from `TELEMETRY_IP_PUBLIC_URL` first, then `https://api.ipify.org`)
and failures fall back to text `null` rather than aborting activation.

`TELEMETRY_DEBUG` is separate and **opt-in**: unset keeps the agent fully
stateless (no state file, no log file), which is the production default. Only
the two payload flags default to on.


## Common Workflows
Document frequently used workflows and commands here.
