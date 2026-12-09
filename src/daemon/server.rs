//! The daemon server core: bind the control socket, accept NDJSON connections,
//! route envelopes to services (or built-in ops), and shut down gracefully.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::{UnixListener, UnixStream};
use tokio::task::{JoinError, JoinSet};
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};
use tokio_util::sync::CancellationToken;

use super::accept::{AcceptBackoff, ConnectionSource};
use super::lifecycle;
use super::paths;
use super::protocol::{DaemonEnvelope, DaemonReply, StatusReport, DAEMON_SERVICE, MAX_LINE_BYTES};
use super::registry::ServiceRegistry;
use super::service::ServiceStream;
use super::single_instance;

/// How long to wait for accepted-but-unfinished connections to drain on
/// shutdown before aborting the stragglers. Generous enough for a normal
/// in-flight dispatch+reply, bounded so a stuck or idle client cannot hang
/// shutdown indefinitely (a service manager would `SIGKILL` us eventually).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a connection may wait, silent, for its next request line before the
/// daemon closes it (#2111).
///
/// Every client opens a connection per operation and sends at once, so a
/// connection that stays silent this long is abandoned — and until it is closed it
/// costs a descriptor, the very resource the daemon was running out of. Applies
/// only while *waiting for a line*: a request being served is never interrupted,
/// and a subscription ([`run_stream`]) takes the connection over and is exempt.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Environment override for [`stream_tick`] (whole seconds; a blank,
/// non-numeric, or `0` value falls back to [`DEFAULT_STREAM_TICK`]).
const ENV_STREAM_TICK: &str = "OMNI_DEV_DAEMON_STREAM_TICK";

/// Default push-subscription re-sample interval when `OMNI_DEV_DAEMON_STREAM_TICK`
/// is unset: how often a subscription re-samples and diffs its snapshot even
/// without a change notification, so purely on-disk state changes (a branch
/// switch, new commits) — which fire **no** registry event — are still reflected
/// within the interval.
///
/// Raised from 3 s to 10 s (#1305): registry changes (a window open/close, a
/// show-closed toggle) still push promptly via the change-notify, so only the
/// periodic re-sample of on-disk git state slows — a modest, tunable freshness
/// cost for a background tree view.
const DEFAULT_STREAM_TICK: Duration = Duration::from_secs(10);

/// The resolved push-subscription re-sample interval: `OMNI_DEV_DAEMON_STREAM_TICK`
/// (whole seconds) when valid, else [`DEFAULT_STREAM_TICK`].
///
/// The worktrees service sizes its coalescing snapshot cache to this same tick
/// (#1303) by calling straight through here, so the shared `build_tree` runs at
/// most once per tick regardless of how many windows are subscribed and the two
/// can never drift.
pub(crate) fn stream_tick() -> Duration {
    duration_secs_from_env(ENV_STREAM_TICK, DEFAULT_STREAM_TICK)
}

/// Reads a whole-seconds [`Duration`] from environment variable `var`, falling
/// back to `default` when the value is unset, blank, non-numeric, or `0` (a
/// zero interval would busy-spin the timer loops that consume it). Shared by the
/// daemon's interval knobs so they parse identically. Delegates to
/// [`duration_secs_from_raw`] so the parse is unit-tested without touching the
/// process environment (the Snowflake `heartbeat_interval_from` pattern).
pub(crate) fn duration_secs_from_env(var: &str, default: Duration) -> Duration {
    duration_secs_from_raw(std::env::var(var).ok(), default)
}

/// Parses a whole-seconds [`Duration`] from a raw env value, falling back to
/// `default` when it is absent, blank, non-numeric, or `0`.
fn duration_secs_from_raw(raw: Option<String>, default: Duration) -> Duration {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map_or(default, Duration::from_secs)
}

/// Configuration for a [`run`] invocation.
#[derive(Debug, Clone)]
pub struct DaemonOptions {
    /// Path the control socket is bound to.
    pub socket_path: PathBuf,
}

/// Runs the daemon until a `SIGTERM`/`SIGINT` or a built-in `shutdown` op,
/// then drains every service and removes the socket.
///
/// Binding the socket doubles as the single-instance lock (see
/// [`single_instance`]).
pub async fn run(registry: ServiceRegistry, opts: DaemonOptions) -> Result<()> {
    run_with_shutdown(Arc::new(registry), opts, CancellationToken::new()).await
}

/// Like [`run`], but with a shared registry and an externally-owned token.
///
/// The menu-bar host uses this to share the [`ServiceRegistry`] with the tray
/// and to stop the daemon from a "Quit" menu action via the
/// [`CancellationToken`].
pub async fn run_with_shutdown(
    registry: Arc<ServiceRegistry>,
    opts: DaemonOptions,
    shutdown: CancellationToken,
) -> Result<()> {
    // Before the first accept: launchd starts the daemon with a soft limit of 256
    // descriptors, which a busy day crosses (#2111).
    lifecycle::raise_nofile_limit();
    if let Some(parent) = opts.socket_path.parent() {
        paths::ensure_dir_0700(parent)?;
    }
    // macOS launchd creates the `StandardErrorPath`/`StandardOutPath` log sink
    // (`daemon.log` beside the socket) under its own umask, not `0600`. Tighten it
    // to owner-only before anything is written, matching the socket/token posture
    // — launchd opens the file at spawn, so it already exists and is empty here.
    // No-op when absent (the systemd-journal path, or a fresh self-bound run) or
    // already tight (the detached-spawn launcher created it `0600`). See #1316.
    tighten_daemon_log(&opts.socket_path);
    paths::check_socket_path_len(&opts.socket_path)?;

    let (listener, socket_activated) = acquire_listener(&opts.socket_path).await?;
    tracing::info!("daemon listening on {}", opts.socket_path.display());

    // Bound the log the daemon's output is sunk to, whatever level it runs at
    // (#2304). Acts only on a `daemon.log` this process is itself writing to, and
    // stops with the daemon.
    let log_cap = super::log_cap::spawn_configured(
        paths::log_path_for_socket(&opts.socket_path),
        shutdown.clone(),
    );

    lifecycle::install_signal_handlers(shutdown.clone());

    // Connection handlers are tracked here rather than detached, so accepted
    // requests can be drained on shutdown instead of being abandoned (#992).
    let mut conns: JoinSet<()> = JoinSet::new();
    accept_loop(&listener, &registry, &shutdown, &mut conns).await;

    // Close the control socket *before* draining (see #993). The accept loop has
    // already exited, so any `connect`+`ping` arriving during the drain below
    // would otherwise sit unaccepted in the backlog and block the caller until
    // process exit. Dropping the listener makes those connects fail fast
    // (ECONNREFUSED) on the self-bound path.
    //
    // Unlinking the path is conditional. On the self-bound path we remove it here
    // — rather than after the drain — to avoid a restart race: a replacement
    // daemon could reclaim the stale socket and rebind its *own* listener
    // mid-drain, and a late unlink would then delete that fresh socket out from
    // under it. On the socket-activated path the socket inode belongs to the
    // service manager (launchd on macOS, systemd on Linux), not us: unlinking it
    // would make the next `connect(path)` hit ENOENT and never re-activate the
    // daemon — so we leave it in place for the manager to reuse on the next demand
    // spawn (#1081).
    drop(listener);
    if !socket_activated {
        remove_socket(&opts.socket_path);
    }

    // Drain in-flight connection handlers before stopping services (#992).
    drain_connections(&mut conns, DRAIN_TIMEOUT).await;

    tracing::info!("daemon shutting down; draining services");
    registry.shutdown_all().await;
    if let Some(task) = log_cap {
        task.abort();
    }
    Ok(())
}

/// Accepts connections from `source` until `shutdown` fires, serving each on its
/// own task tracked in `conns`.
///
/// A failed `accept` — in practice `EMFILE`/`ENFILE` once descriptors run out — is
/// retried after an exponentially growing pause instead of at once (#2111). The
/// pending connection stays in the backlog on failure, so an immediate retry
/// fails identically: it would burn a core and flood the log, while a pause lets
/// in-flight requests finish and hand their descriptors back. The pause races
/// `shutdown`, so a stop request is never held up by it.
async fn accept_loop<S: ConnectionSource>(
    source: &S,
    registry: &Arc<ServiceRegistry>,
    shutdown: &CancellationToken,
    conns: &mut JoinSet<()>,
) {
    let mut backoff = AcceptBackoff::new();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = source.accept() => match accepted {
                Ok(stream) => {
                    if let Some(recovery) = backoff.on_success(Instant::now()) {
                        registry.credit_accept_outage(recovery.outage);
                        if recovery.announce {
                            tracing::info!(
                                failures = recovery.failures,
                                outage = ?recovery.duration,
                                "daemon accept recovered"
                            );
                        }
                    }
                    conns.spawn(handle_connection(
                        stream,
                        registry.clone(),
                        shutdown.clone(),
                        IDLE_TIMEOUT,
                    ));
                }
                Err(e) => {
                    let step = backoff.on_failure(Instant::now());
                    // Credited as it happens, not just on recovery, because the
                    // tray and `status` read (and so reap) the registries
                    // throughout an outage that may never end.
                    registry.credit_accept_outage(step.outage);
                    if step.log {
                        tracing::warn!(
                            "daemon accept error: {e} (backing off; further errors are not logged for 30s)"
                        );
                    }
                    // Finished handlers give their descriptor back when their task
                    // completes, not when `join_next` reaps it, so not reaping
                    // during this pause costs bookkeeping only.
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(step.delay) => {}
                    }
                }
            },
            // Reap finished handlers during normal operation so the set does
            // not grow unbounded over a long-lived daemon. The guard disables
            // this arm when empty (an empty `JoinSet` yields `None` at once,
            // which would otherwise busy-loop the select).
            joined = conns.join_next(), if !conns.is_empty() => {
                if let Some(result) = joined {
                    note_reaped(result);
                }
            }
        }
    }
}

/// Acquires the control-socket listener, returning it alongside whether the
/// service manager owns the socket inode (i.e. the daemon was socket-activated).
///
/// On macOS (launchd) and Linux (systemd) the daemon is normally
/// **socket-activated**: the service manager creates and owns the listening
/// socket and hands us the inherited fd (`launchd::launchd_listener` /
/// `systemd::systemd_listener` — plain code spans, not intra-doc links, since
/// those modules are OS-gated and absent from the cross-platform docs build), so
/// there is no bind and no single-instance handling — the manager guarantees at
/// most one spawn per socket. When that lookup reports no inherited socket (a
/// manual `daemon run` from a shell, CI, the detached-spawn fallback, or any
/// other platform) the daemon binds the socket itself via
/// [`single_instance::bind_or_reclaim`], which doubles as the single-instance
/// lock. The returned bool gates whether shutdown unlinks the path: a
/// manager-owned inode must be left in place to re-activate (#1081).
async fn acquire_listener(socket_path: &Path) -> Result<(UnixListener, bool)> {
    #[cfg(target_os = "macos")]
    if let Some(listener) = super::launchd::launchd_listener("Listener")? {
        tracing::info!("daemon adopting launchd-activated control socket");
        return Ok((listener, true));
    }
    #[cfg(target_os = "linux")]
    if let Some(listener) = super::systemd::systemd_listener()? {
        tracing::info!("daemon adopting systemd-activated control socket");
        return Ok((listener, true));
    }
    let listener = single_instance::bind_or_reclaim(socket_path).await?;
    Ok((listener, false))
}

/// Tightens the daemon log co-located with the socket (`daemon.log`) to
/// owner-only (`0600`) if it exists.
///
/// The launchd-spawned daemon inherits its stdout/stderr from a
/// `StandardErrorPath`/`StandardOutPath` sink launchd creates under its own umask
/// (not `0600`), so the daemon re-tightens it to match the socket/token posture
/// (#1316). Best-effort and idempotent: absent on the systemd-journal path and a
/// no-op where the detached-spawn launcher already created it `0600`. A failure
/// is logged, never fatal — the daemon must still come up.
fn tighten_daemon_log(socket_path: &Path) {
    let log_path = paths::log_path_for_socket(socket_path);
    if !log_path.exists() {
        return;
    }
    if let Err(e) = paths::set_file_0600(&log_path) {
        tracing::warn!("failed to tighten {} to 0600: {e}", log_path.display());
    }
}

/// Removes the control-socket file, tolerating its absence (a replacement
/// daemon may have already reclaimed it). Any other error is logged, not fatal.
fn remove_socket(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!("failed to remove socket {}: {e}", path.display());
        }
    }
}

/// Logs a reaped connection task that ended by panicking; clean exits and
/// cancellations are ignored. Shared by the accept-loop reaper and the drain so
/// both report a crashed handler the same way.
fn note_reaped(result: Result<(), JoinError>) {
    if let Err(e) = result {
        if e.is_panic() {
            tracing::warn!("daemon connection task panicked: {e}");
        }
    }
}

/// Awaits outstanding connection handlers (bounded by `timeout`) so an accepted
/// request finishes its dispatch+reply before the daemon tears down. Called once
/// the accept loop has stopped and *before* `shutdown_all()`, since in-flight
/// handlers may still be dispatching into live services. Stragglers past the
/// deadline are aborted rather than allowed to hang shutdown. (`timeout` is a
/// parameter, fixed to [`DRAIN_TIMEOUT`] in production, so tests can drive the
/// abort path without a multi-second wait.)
async fn drain_connections(conns: &mut JoinSet<()>, timeout: Duration) {
    let count = conns.len();
    if count == 0 {
        return;
    }
    tracing::info!("draining {count} in-flight connection(s)");
    let drain = async {
        while let Some(result) = conns.join_next().await {
            note_reaped(result);
        }
    };
    if tokio::time::timeout(timeout, drain).await.is_err() {
        tracing::warn!(
            "timed out draining connections after {timeout:?}; aborting {} straggler(s)",
            conns.len()
        );
        conns.abort_all();
        while conns.join_next().await.is_some() {}
    }
}

/// Serves one client connection: decode each NDJSON line, dispatch it, and
/// write back one reply line, until the client hangs up or a read/write error.
///
/// The normal request→one-reply path has deliberately no `shutdown.cancelled()`
/// arm: an accepted line always finishes its dispatch+reply, and shutdown is
/// handled by the server draining these tasks (see [`drain_connections`]). A
/// **subscription** op is the exception — it takes over the connection via
/// [`run_stream`], which *does* select on `shutdown` so a long-lived stream is
/// torn down promptly on drain rather than waiting out [`DRAIN_TIMEOUT`].
/// `shutdown` is threaded through for both (also the built-in `shutdown` op, see
/// [`handle_builtin`]).
///
/// A connection that sends nothing for `idle_timeout` is closed (#2111), so a
/// client that connected and went away cannot hold a descriptor indefinitely.
async fn handle_connection(
    stream: UnixStream,
    registry: Arc<ServiceRegistry>,
    shutdown: CancellationToken,
    idle_timeout: Duration,
) {
    let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
    loop {
        let line = match tokio::time::timeout(idle_timeout, framed.next()).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(_elapsed) => {
                tracing::debug!(?idle_timeout, "closing an idle control-socket connection");
                break;
            }
        };
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                // A decode error ends the `Framed` stream (the next poll yields
                // `None`), so there is nothing more to serve on this connection:
                // reply once (best effort) and close. `MaxLineLengthExceeded`
                // additionally puts the codec in discard mode — the
                // unbounded-growth case the cap exists to stop (#989) — so it
                // gets a clearer message.
                let msg = match e {
                    LinesCodecError::MaxLineLengthExceeded => {
                        format!("request line exceeds the {MAX_LINE_BYTES}-byte limit")
                    }
                    LinesCodecError::Io(io) => format!("read error: {io}"),
                };
                let _ = send_reply(&mut framed, DaemonReply::err(msg)).await;
                break;
            }
        };

        // Parse once, so a subscription op can be detected before it is
        // dispatched as a normal one-reply op. A malformed envelope replies with
        // an error but keeps the connection open, matching the pre-#1267 path.
        let envelope: DaemonEnvelope = match serde_json::from_str(&line) {
            Ok(envelope) => envelope,
            Err(e) => {
                if !send_reply(
                    &mut framed,
                    DaemonReply::err(format!("invalid envelope: {e}")),
                )
                .await
                {
                    break;
                }
                continue;
            }
        };

        // A streaming op takes over the connection for its whole lifetime: it
        // never returns a single reply, so once `run_stream` finishes (client
        // gone or daemon shutting down) the connection is done.
        if let Some(name) = envelope.service.as_deref() {
            if name != DAEMON_SERVICE {
                if let Some(stream) = registry.subscribe(name, &envelope.op, &envelope.payload) {
                    run_stream(&mut framed, stream, &shutdown, name, &envelope.op).await;
                    return;
                }
            }
        }

        let reply = dispatch_envelope(envelope, &registry, &shutdown).await;
        if !send_reply(&mut framed, reply).await {
            break;
        }
    }
}

/// Reasons a subscription ends; no incoming line content is retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    ClientCancel,
    ClientEof,
    ReadDecodeError,
    DaemonShutdown,
    WriteFailure,
}

fn inbound_end(line: Option<Result<String, LinesCodecError>>) -> StreamEnd {
    match line {
        Some(Ok(_)) => StreamEnd::ClientCancel,
        None => StreamEnd::ClientEof,
        Some(Err(_)) => StreamEnd::ReadDecodeError,
    }
}

/// Drives a push subscription over `framed` until the client goes away or the
/// daemon shuts down. Sends an initial snapshot, then re-samples the stream on
/// each change notification and on a periodic [`stream_tick`], pushing **only**
/// snapshots that differ from the last one sent — so identical frames are never
/// duplicated (the acceptance criterion). Mirrors the browser bridge's
/// `start_stream` coalescing shape, but on the control socket.
///
/// The subscription owns the connection for its lifetime: any further inbound
/// line is treated as an explicit cancel and ends the stream, matching the
/// one-op-per-connection the companion uses (a dedicated subscribe socket).
async fn run_stream(
    framed: &mut Framed<UnixStream, LinesCodec>,
    mut stream: Box<dyn ServiceStream>,
    shutdown: &CancellationToken,
    service: &str,
    op: &str,
) -> StreamEnd {
    tracing::debug!(service, op, "subscription_started");
    let mut pushed = 0_u64;
    let mut suppressed = 0_u64;
    let mut last = stream.snapshot().await;
    let end = if !send_reply(framed, DaemonReply::ok(last.clone())).await {
        StreamEnd::WriteFailure
    } else {
        pushed += 1;
        tracing::trace!(
            service,
            op,
            trigger = "initial",
            outcome = "pushed",
            "subscription_sample"
        );
        let mut tick = tokio::time::interval(stream_tick());
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            let trigger = tokio::select! {
                () = stream.changed() => "change_notification",
                _ = tick.tick() => "periodic_tick",
                line = framed.next() => {
                    // A line is cancel, EOF is hangup, and a codec error is a
                    // broken read. Never log the line (it may contain content).
                    if let Some(Err(error)) = &line {
                        tracing::debug!(service, op, %error, "subscription_read_failed");
                    }
                    break inbound_end(line);
                },
                () = shutdown.cancelled() => break StreamEnd::DaemonShutdown,
            };
            let snap = stream.snapshot().await;
            if snap != last {
                if !send_reply(framed, DaemonReply::ok(snap.clone())).await {
                    break StreamEnd::WriteFailure;
                }
                pushed = pushed.saturating_add(1);
                last = snap;
                tracing::trace!(
                    service,
                    op,
                    trigger,
                    outcome = "pushed",
                    "subscription_sample"
                );
            } else {
                suppressed = suppressed.saturating_add(1);
                tracing::trace!(
                    service,
                    op,
                    trigger,
                    outcome = "suppressed_identical",
                    "subscription_sample"
                );
            }
        }
    };
    tracing::debug!(service, op, outcome = ?end, pushed, suppressed, "subscription_ended");
    end
}

/// Encodes and writes one reply line. Returns `false` when the connection
/// should be closed (encode failed, or the write failed).
async fn send_reply(framed: &mut Framed<UnixStream, LinesCodec>, reply: DaemonReply) -> bool {
    let encoded = match serde_json::to_string(&reply) {
        Ok(encoded) => encoded,
        Err(e) => {
            tracing::warn!("failed to encode daemon reply: {e}");
            return false;
        }
    };
    if let Err(e) = framed.send(encoded).await {
        tracing::warn!(error = %e, "daemon_client_write_failed");
        return false;
    }
    true
}

/// Produces the one-reply response for a (already-parsed, non-streaming)
/// request envelope. Streaming ops are peeled off earlier in
/// [`handle_connection`]; everything else routes here.
async fn dispatch_envelope(
    envelope: DaemonEnvelope,
    registry: &ServiceRegistry,
    shutdown: &CancellationToken,
) -> DaemonReply {
    match envelope.service.as_deref() {
        None | Some(DAEMON_SERVICE) => {
            let reply = handle_builtin(&envelope.op, registry, shutdown).await;
            if !reply.ok {
                tracing::warn!(service = DAEMON_SERVICE, op = %envelope.op, error = ?reply.error, "daemon_dispatch_failed");
            }
            reply
        }
        Some(name) => {
            // Correlate any HTTP the service issues to the originating client's
            // invocation, when it threaded its id across the socket (#1198).
            // Built-in ops issue no HTTP, so only the service path is scoped.
            let dispatch = registry.dispatch(name, &envelope.op, envelope.payload);
            let result = match envelope.origin_invocation_id {
                Some(origin) => crate::request_log::scope_origin_id(origin, dispatch).await,
                None => dispatch.await,
            };
            match result {
                Ok(payload) => DaemonReply::ok(payload),
                // `{:#}` includes the full anyhow source chain (e.g. "Snowflake
                // query failed: snowflake server error (000630): …") so the
                // client can see the underlying cause, not just the top-level
                // wrapper.
                Err(e) => {
                    tracing::warn!(service = name, op = %envelope.op, error = %format!("{e:#}"), "daemon_dispatch_failed");
                    DaemonReply::err(format!("{e:#}"))
                }
            }
        }
    }
}

/// Handles the daemon's own built-in operations.
async fn handle_builtin(
    op: &str,
    registry: &ServiceRegistry,
    shutdown: &CancellationToken,
) -> DaemonReply {
    match op {
        // Carry the daemon binary's version and git provenance so a client can
        // detect it is talking to a stale resident daemon after a binary upgrade
        // (#1113, #1374). Provenance keys are added only when present, keeping the
        // reply byte-identical to a pre-#1374 daemon's when built without git.
        "ping" => {
            let mut payload = serde_json::Map::new();
            payload.insert("pong".to_string(), json!(true));
            payload.insert("version".to_string(), json!(crate::VERSION));
            if let Ok(serde_json::Value::Object(prov)) =
                serde_json::to_value(crate::build_info::provenance())
            {
                payload.extend(prov);
            }
            DaemonReply::ok(serde_json::Value::Object(payload))
        }
        "status" => {
            // `current()` stamps the build-time fields (version + git provenance,
            // #1374); the runtime rate-limit reading (#1375) is injected after.
            let mut report = StatusReport::current(registry.statuses().await);
            report.github_rate_limit = registry.github_rate_limit();
            report.hosts_all = registry.hosts_all();
            match serde_json::to_value(report) {
                Ok(payload) => DaemonReply::ok(payload),
                Err(e) => DaemonReply::err(format!("failed to encode status: {e}")),
            }
        }
        "shutdown" => {
            shutdown.cancel();
            DaemonReply::ok(json!({ "stopping": true }))
        }
        other => DaemonReply::err(format!("unknown daemon op: {other}")),
    }
}

/// Resolves the control-socket path: the explicit override, or the per-user
/// default from [`paths::socket_path`].
pub fn resolve_socket(socket: Option<PathBuf>) -> Result<PathBuf> {
    match socket {
        Some(path) => Ok(path),
        None => paths::socket_path().context("failed to resolve the default daemon socket path"),
    }
}

// The daemon-server tests that bind a socket (and thus mutate the process-global
// umask via `bind_or_reclaim`) live in `tests/daemon_socket.rs`, isolated in
// their own process so the umask write cannot race the library's other parallel
// unit tests. See #1017. The tests below are socket-free: they exercise the
// connection-draining logic directly, with no `bind`, so they stay here.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {

    #[tokio::test]
    async fn subscriptions_report_all_terminal_causes() {
        use tokio::io::AsyncWriteExt;
        for expected in [
            StreamEnd::ClientCancel,
            StreamEnd::ClientEof,
            StreamEnd::ReadDecodeError,
            StreamEnd::DaemonShutdown,
            StreamEnd::WriteFailure,
        ] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let (_tx, rx) = watch::channel(0_u64);
            let fake = FakeStream {
                rx,
                snap: Arc::new(StdMutex::new(json!({"n":0}))),
            };
            let token = CancellationToken::new();
            let shutdown = token.clone();
            let task = tokio::spawn(async move {
                let mut framed = Framed::new(server, LinesCodec::new_with_max_length(64));
                crate::test_support::capture_future_at(
                    tracing::Level::TRACE,
                    run_stream(
                        &mut framed,
                        Box::new(fake),
                        &shutdown,
                        "sessions",
                        "subscribe",
                    ),
                )
                .await
            });
            if expected == StreamEnd::WriteFailure {
                drop(client);
            } else {
                let mut reader = BufReader::new(&mut client);
                let _ = read_reply(&mut reader).await;
                drop(reader);
                match expected {
                    StreamEnd::ClientCancel => {
                        client.write_all(b"cancel\n").await.unwrap();
                    }
                    StreamEnd::ClientEof => {
                        client.shutdown().await.unwrap();
                    }
                    StreamEnd::ReadDecodeError => {
                        client.write_all(&[b'x'; 65]).await.unwrap();
                    }
                    StreamEnd::DaemonShutdown => token.cancel(),
                    StreamEnd::WriteFailure => unreachable!(),
                }
            }
            let (cause, logs) = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cause, expected);
            assert!(logs.contains("subscription_started"));
            assert!(logs.contains("subscription_ended"));
            assert!(logs.contains(&format!("outcome={expected:?}")));
            if expected != StreamEnd::WriteFailure {
                assert!(logs.contains("pushed=1"));
            }
        }
    }

    #[test]
    fn inbound_subscription_end_reasons_are_distinct() {
        assert_eq!(
            super::inbound_end(Some(Ok("cancel".into()))),
            super::StreamEnd::ClientCancel
        );
        assert_eq!(super::inbound_end(None), super::StreamEnd::ClientEof);
        assert_eq!(
            super::inbound_end(Some(Err(LinesCodecError::MaxLineLengthExceeded))),
            super::StreamEnd::ReadDecodeError
        );
    }

    use super::*;

    #[test]
    fn tighten_daemon_log_sets_0600_and_tolerates_absence() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");

        // No log yet → best-effort no-op, no panic.
        tighten_daemon_log(&socket);

        // A launchd-created log lands with a looser umask mode; tighten it to 0600.
        let log = paths::log_path_for_socket(&socket);
        std::fs::write(&log, b"daemon listening on ...\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        tighten_daemon_log(&socket);
        assert_eq!(
            std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn drain_connections_returns_immediately_when_empty() {
        let mut conns: JoinSet<()> = JoinSet::new();
        drain_connections(&mut conns, Duration::from_secs(5)).await;
        assert!(conns.is_empty());
    }

    #[tokio::test]
    async fn drain_connections_awaits_completed_tasks() {
        let mut conns: JoinSet<()> = JoinSet::new();
        conns.spawn(async {});
        drain_connections(&mut conns, Duration::from_secs(5)).await;
        // Every tracked handler was joined.
        assert!(conns.is_empty());
    }

    #[tokio::test]
    async fn drain_connections_times_out_and_aborts_stragglers() {
        let mut conns: JoinSet<()> = JoinSet::new();
        // A task that never finishes on its own forces the timeout + abort path;
        // the only way `drain_connections` can return is by aborting it.
        conns.spawn(std::future::pending::<()>());
        drain_connections(&mut conns, Duration::from_millis(50)).await;
        assert!(
            conns.is_empty(),
            "straggler should have been aborted and joined"
        );
    }

    #[tokio::test]
    async fn note_reaped_ignores_success_and_logs_panic() {
        // A clean exit is a no-op.
        note_reaped(Ok(()));
        // A panicked handler yields a `JoinError` with `is_panic()`, which
        // `note_reaped` logs (and must not propagate).
        let mut js: JoinSet<()> = JoinSet::new();
        js.spawn(async { panic!("boom") });
        let result = js.join_next().await.unwrap();
        assert!(result.is_err());
        note_reaped(result);
    }

    #[test]
    fn duration_secs_from_raw_parses_seconds_and_falls_back_on_junk() {
        let default = Duration::from_secs(10);
        // Absent / blank / non-numeric / zero all fall back to the default;
        // `0` must not slip through — it would busy-spin the timer loops.
        assert_eq!(duration_secs_from_raw(None, default), default);
        assert_eq!(
            duration_secs_from_raw(Some(String::new()), default),
            default
        );
        assert_eq!(
            duration_secs_from_raw(Some("garbage".to_string()), default),
            default
        );
        assert_eq!(
            duration_secs_from_raw(Some(" 0 ".to_string()), default),
            default
        );
        // A valid whole-seconds value wins over the default, trimming whitespace.
        assert_eq!(
            duration_secs_from_raw(Some("30".to_string()), default),
            Duration::from_secs(30)
        );
        assert_eq!(
            duration_secs_from_raw(Some("  5\n".to_string()), default),
            Duration::from_secs(5)
        );
    }

    // --- Push-subscription streaming (#1267) --------------------------------
    //
    // `UnixStream::pair()` is an unbound, connected socket pair — no `bind`, so
    // no umask mutation — so these `run_stream` tests stay here (in-process)
    // rather than in the socket-binding `tests/daemon_socket.rs` binary.

    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::sync::watch;

    /// A controllable [`ServiceStream`] for driving `run_stream` directly: the
    /// test bumps `tx` to wake it and swaps `snap` to change what it reports.
    struct FakeStream {
        rx: watch::Receiver<u64>,
        snap: Arc<StdMutex<serde_json::Value>>,
    }

    #[async_trait::async_trait]
    impl ServiceStream for FakeStream {
        async fn changed(&mut self) {
            // Mirror the real impl: park (rather than spin) once the sender drops.
            if self.rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        async fn snapshot(&self) -> serde_json::Value {
            self.snap.lock().unwrap().clone()
        }
    }

    /// Reads one NDJSON reply line from the client end, asserting it is not EOF.
    /// Generic over the reader so it works on both an owned `BufReader<UnixStream>`
    /// and one wrapping a `&mut UnixStream` (test 2 keeps the stream to write to).
    async fn read_reply<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> DaemonReply {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "expected a reply line, got EOF");
        serde_json::from_str(line.trim_end()).unwrap()
    }

    #[tokio::test]
    async fn run_stream_pushes_initial_then_deltas_and_dedupes() {
        let (client, server) = UnixStream::pair().unwrap();
        let (tx, rx) = watch::channel(0u64);
        let snap = Arc::new(StdMutex::new(json!({ "n": 0 })));
        let fake = FakeStream {
            rx,
            snap: snap.clone(),
        };
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();

        let server_task = tokio::spawn(async move {
            let mut framed = Framed::new(server, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
            run_stream(
                &mut framed,
                Box::new(fake),
                &server_shutdown,
                "fake",
                "subscribe",
            )
            .await;
        });

        let mut reader = BufReader::new(client);

        // 1) The initial snapshot is pushed up front.
        let initial = read_reply(&mut reader).await;
        assert!(initial.ok);
        assert_eq!(initial.payload, json!({ "n": 0 }));

        // 2) A wake whose snapshot is unchanged is NOT re-sent (the diff dedupes).
        //    Then a real change is. Because the next frame we read is the changed
        //    one, a spurious duplicate of `{n:0}` would fail this assertion.
        tx.send(1).unwrap(); // wake; snapshot still {n:0} → suppressed
        *snap.lock().unwrap() = json!({ "n": 1 });
        tx.send(2).unwrap(); // wake; snapshot now {n:1} → pushed
        let delta = read_reply(&mut reader).await;
        assert_eq!(delta.payload, json!({ "n": 1 }));

        // 3) Shutdown tears the stream down cleanly: the client hits EOF.
        shutdown.cancel();
        let mut tail = String::new();
        let n = reader.read_line(&mut tail).await.unwrap();
        assert_eq!(n, 0, "stream should close cleanly on shutdown");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn run_stream_ends_when_client_sends_a_line() {
        use tokio::io::AsyncWriteExt;

        let (mut client, server) = UnixStream::pair().unwrap();
        let (_tx, rx) = watch::channel(0u64);
        let snap = Arc::new(StdMutex::new(json!({ "n": 0 })));
        let fake = FakeStream { rx, snap };
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();

        let server_task = tokio::spawn(async move {
            let mut framed = Framed::new(server, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
            run_stream(
                &mut framed,
                Box::new(fake),
                &server_shutdown,
                "fake",
                "subscribe",
            )
            .await;
        });

        let mut reader = BufReader::new(&mut client);
        let _initial = read_reply(&mut reader).await;
        // Release the borrow of `client` so it can be written to below.
        drop(reader);

        // Any inbound line is a cancel: the stream ends and the task completes
        // even though shutdown was never signalled.
        client.write_all(b"cancel\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("run_stream should end after a client line")
            .unwrap();
    }

    /// `handle_connection`'s parse/route path: a malformed envelope replies with
    /// an error but keeps the connection open, and a well-formed non-subscribe op
    /// then falls through the streaming check to the normal one-reply dispatch.
    #[tokio::test]
    async fn handle_connection_rejects_bad_envelope_then_serves_normal_op() {
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let mut registry = ServiceRegistry::new();
        registry.register(Arc::new(
            crate::daemon::services::worktrees::WorktreesService::new(),
        ));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(handle_connection(
            server,
            Arc::new(registry),
            shutdown,
            IDLE_TIMEOUT,
        ));

        let (read_half, mut write_half) = client.into_split();
        let mut reader = BufReader::new(read_half);

        // 1) A syntactically invalid line → error reply; the connection stays up.
        write_half.write_all(b"not json\n").await.unwrap();
        let bad = read_reply(&mut reader).await;
        assert!(!bad.ok);
        assert!(bad.error.unwrap().contains("invalid envelope"));

        // 2) A well-formed non-subscribe op is served on the same connection
        //    (the streaming check declines `list`, so it dispatches normally).
        let env = serde_json::to_string(&DaemonEnvelope::service(
            "worktrees",
            "list",
            serde_json::Value::Null,
        ))
        .unwrap();
        write_half.write_all(env.as_bytes()).await.unwrap();
        write_half.write_all(b"\n").await.unwrap();
        let listed = read_reply(&mut reader).await;
        assert!(listed.ok);
        assert!(listed.payload.get("windows").is_some());

        // Client hangs up → the handler task ends cleanly.
        drop(write_half);
        drop(reader);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("handler should end after the client hangs up")
            .unwrap();
    }

    /// `handle_connection` routes a `subscribe` op into streaming mode: the
    /// client gets the pushed initial snapshot, and daemon shutdown ends both the
    /// stream and the handler task.
    #[tokio::test]
    async fn handle_connection_enters_streaming_for_subscribe() {
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let mut registry = ServiceRegistry::new();
        registry.register(Arc::new(
            crate::daemon::services::worktrees::WorktreesService::new(),
        ));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(handle_connection(
            server,
            Arc::new(registry),
            shutdown.clone(),
            IDLE_TIMEOUT,
        ));

        let (read_half, mut write_half) = client.into_split();
        let mut reader = BufReader::new(read_half);
        let env = serde_json::to_string(&DaemonEnvelope::service(
            "worktrees",
            "subscribe",
            serde_json::Value::Null,
        ))
        .unwrap();
        write_half.write_all(env.as_bytes()).await.unwrap();
        write_half.write_all(b"\n").await.unwrap();

        // The subscription pushes an initial snapshot (no windows → empty repos),
        // with the show/hide-closed toggle at its default (show all).
        let initial = read_reply(&mut reader).await;
        assert!(initial.ok);
        assert_eq!(initial.payload, json!({ "repos": [], "show_closed": true }));

        // Shutdown ends the stream and the handler task.
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("shutdown should end the streaming handler")
            .unwrap();
    }

    /// A pushed delta that cannot be written ends the stream as a write failure.
    /// The server end shuts down its own write half after the initial snapshot,
    /// so the next push fails while the read side is still open — dropping the
    /// client instead would race the failing write against the EOF it also causes.
    #[tokio::test]
    async fn run_stream_ends_when_a_pushed_delta_cannot_be_written() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server = server.into_std().unwrap();
        let hangup = server.try_clone().unwrap();
        let server = UnixStream::from_std(server).unwrap();
        let (tx, rx) = watch::channel(0u64);
        let snap = Arc::new(StdMutex::new(json!({ "n": 0 })));
        let fake = FakeStream {
            rx,
            snap: Arc::clone(&snap),
        };
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(async move {
            let mut framed = Framed::new(server, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
            run_stream(&mut framed, Box::new(fake), &shutdown, "fake", "subscribe").await
        });

        let mut reader = BufReader::new(&mut client);
        read_reply(&mut reader).await;
        hangup.shutdown(std::net::Shutdown::Write).unwrap();
        *snap.lock().unwrap() = json!({ "n": 1 });
        tx.send(1).unwrap();

        let end = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("run_stream should end when a push cannot be written")
            .unwrap();
        assert_eq!(end, StreamEnd::WriteFailure);
    }

    /// `run_stream` returns immediately when even the initial snapshot cannot be
    /// sent (the client is already gone) rather than entering the select loop.
    #[tokio::test]
    async fn run_stream_returns_when_initial_send_fails() {
        let (client, server) = UnixStream::pair().unwrap();
        // Close the peer before `run_stream` writes, so the first send fails.
        drop(client);
        let (_tx, rx) = watch::channel(0u64);
        let fake = FakeStream {
            rx,
            snap: Arc::new(StdMutex::new(json!({ "n": 0 }))),
        };
        let shutdown = CancellationToken::new();
        let mut framed = Framed::new(server, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
        tokio::time::timeout(
            Duration::from_secs(2),
            run_stream(&mut framed, Box::new(fake), &shutdown, "fake", "subscribe"),
        )
        .await
        .expect("run_stream should return promptly when the initial send fails");
    }
    // --- Idle connections (#2111) --------------------------------------------

    fn ping_line() -> &'static [u8] {
        b"{\"op\":\"ping\"}\n"
    }

    /// A client that connects and never sends is dropped after the idle timeout,
    /// handing its descriptor back, rather than being held until the daemon exits.
    #[tokio::test]
    async fn handle_connection_closes_a_connection_that_never_sends() {
        use tokio::io::AsyncReadExt;

        let (mut client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_connection(
            server,
            worktrees_registry(),
            CancellationToken::new(),
            Duration::from_millis(50),
        ));

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("an idle connection should be closed")
            .unwrap();
        // The daemon's end is gone, so the client reads EOF rather than blocking.
        let mut buf = Vec::new();
        assert_eq!(client.read_to_end(&mut buf).await.unwrap(), 0);
    }

    /// The timeout is per wait, not per connection: a client that keeps sending
    /// inside the window stays connected for far longer than the window.
    #[tokio::test]
    async fn handle_connection_stays_open_while_requests_keep_arriving() {
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_connection(
            server,
            worktrees_registry(),
            CancellationToken::new(),
            Duration::from_millis(600),
        ));
        let (read_half, mut write_half) = client.into_split();
        let mut reader = BufReader::new(read_half);

        for _ in 0..3 {
            write_half.write_all(ping_line()).await.unwrap();
            assert!(read_reply(&mut reader).await.ok);
            // Each pause is well inside the window; together they exceed it.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(
            !task.is_finished(),
            "the connection was closed while active"
        );
    }

    /// A subscription takes the connection over, so it may sit silent indefinitely.
    #[tokio::test]
    async fn handle_connection_does_not_time_out_a_subscription() {
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(handle_connection(
            server,
            worktrees_registry(),
            shutdown.clone(),
            Duration::from_millis(50),
        ));
        let (read_half, mut write_half) = client.into_split();
        let mut reader = BufReader::new(read_half);
        let env = serde_json::to_string(&DaemonEnvelope::service(
            "worktrees",
            "subscribe",
            serde_json::Value::Null,
        ))
        .unwrap();
        write_half.write_all(env.as_bytes()).await.unwrap();
        write_half.write_all(b"\n").await.unwrap();
        assert!(read_reply(&mut reader).await.ok);

        // Several idle windows pass with nothing sent in either direction.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!task.is_finished(), "the idle timeout cut a subscription");

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("shutdown still ends the stream")
            .unwrap();
    }

    /// The timeout covers only the wait for a request line: a request being
    /// served is never cut off, however long it takes.
    #[tokio::test]
    async fn handle_connection_never_interrupts_a_request_in_progress() {
        use crate::daemon::testutil::StubService;
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let mut registry = ServiceRegistry::new();
        // An answer that takes longer than the idle window.
        registry.register(Arc::new(StubService::slow(
            "slow",
            Duration::from_millis(250),
        )));
        let task = tokio::spawn(handle_connection(
            server,
            Arc::new(registry),
            CancellationToken::new(),
            Duration::from_millis(50),
        ));
        let (read_half, mut write_half) = client.into_split();
        let mut reader = BufReader::new(read_half);
        let env = serde_json::to_string(&DaemonEnvelope::service(
            "slow",
            "work",
            serde_json::Value::Null,
        ))
        .unwrap();
        write_half.write_all(env.as_bytes()).await.unwrap();
        write_half.write_all(b"\n").await.unwrap();

        // The 250ms answer outlasts the 50ms window and still arrives.
        let reply = read_reply(&mut reader).await;
        assert!(reply.ok);
        assert_eq!(reply.payload, json!({ "done": true }));
        drop(task);
    }

    // --- Accept-error backoff (#2111) ----------------------------------------

    /// EMFILE ("Too many open files"), the error the daemon hit in production.
    fn emfile() -> std::io::Error {
        std::io::Error::from_raw_os_error(24)
    }

    /// A [`ConnectionSource`] that replays a script, then parks (like a quiet
    /// listener). Counts every `accept` so a test can tell a paced retry from a spin.
    struct ScriptedSource {
        script: StdMutex<std::collections::VecDeque<std::io::Result<UnixStream>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedSource {
        fn new(script: Vec<std::io::Result<UnixStream>>) -> Self {
            Self {
                script: StdMutex::new(script.into()),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl ConnectionSource for ScriptedSource {
        async fn accept(&self) -> std::io::Result<UnixStream> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self.script.lock().unwrap().pop_front();
            match next {
                Some(result) => result,
                None => std::future::pending().await,
            }
        }
    }

    fn worktrees_registry() -> Arc<ServiceRegistry> {
        let mut registry = ServiceRegistry::new();
        registry.register(Arc::new(
            crate::daemon::services::worktrees::WorktreesService::new(),
        ));
        Arc::new(registry)
    }

    /// Accept errors are retried on a growing delay — not in a tight loop — and the
    /// loop then serves the first connection that does arrive, on the same
    /// instance, with nothing lost to the earlier failures.
    #[tokio::test]
    async fn accept_loop_backs_off_on_errors_then_serves_the_next_connection() {
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let source = ScriptedSource::new(vec![
            Err(emfile()),
            Err(emfile()),
            Err(emfile()),
            Ok(server),
        ]);
        let registry = worktrees_registry();
        let shutdown = CancellationToken::new();
        let mut conns: JoinSet<()> = JoinSet::new();

        let started = Instant::now();
        let serving = async {
            accept_loop(&source, &registry, &shutdown, &mut conns).await;
        };
        let talking = async {
            let (read_half, mut write_half) = client.into_split();
            let mut reader = BufReader::new(read_half);
            write_half.write_all(b"{\"op\":\"ping\"}\n").await.unwrap();
            let reply = read_reply(&mut reader).await;
            shutdown.cancel();
            reply
        };
        let ((), reply) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serving, talking)
        })
        .await
        .expect("the loop should recover and serve");

        assert!(reply.ok, "{reply:?}");
        // Three failures back off 5ms + 10ms + 20ms before the fourth `accept`
        // succeeds; a loop that retried at once would finish in well under that.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(35),
            "retried too fast: {elapsed:?}"
        );
        // Three failed attempts, the success, and the parked fifth the shutdown
        // interrupted — nothing like the thousands a spinning loop would make.
        assert!(source.calls() <= 5, "spun: {} accept calls", source.calls());
    }

    /// The time the daemon spent unable to accept is credited to its services as
    /// it passes, so a registry does not age clients out for silence the daemon
    /// itself caused (#2111). The credits sum to the whole outage.
    #[tokio::test]
    async fn accept_loop_credits_the_outage_to_the_services() {
        use crate::daemon::testutil::StubService;
        use tokio::io::AsyncWriteExt;

        let (client, server) = UnixStream::pair().unwrap();
        let source = ScriptedSource::new(vec![
            Err(emfile()),
            Err(emfile()),
            Err(emfile()),
            Ok(server),
        ]);
        let recorder = Arc::new(StubService::new("recorder"));
        let mut registry = ServiceRegistry::new();
        registry.register(recorder.clone());
        let registry = Arc::new(registry);
        let shutdown = CancellationToken::new();
        let mut conns: JoinSet<()> = JoinSet::new();

        let talking = async {
            // Serving the connection proves the loop got past the failures.
            let (read_half, mut write_half) = client.into_split();
            let mut reader = BufReader::new(read_half);
            write_half.write_all(b"{\"op\":\"ping\"}\n").await.unwrap();
            read_reply(&mut reader).await;
            shutdown.cancel();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                accept_loop(&source, &registry, &shutdown, &mut conns),
                talking
            )
        })
        .await
        .expect("the loop should recover and serve");

        let credited = recorder.credited();
        // Three failures and the recovery each report once; the first failure has
        // nothing to credit yet.
        assert_eq!(credited.len(), 4, "{credited:?}");
        assert_eq!(credited[0], Duration::ZERO);
        // The sleeps between the attempts (5 + 10 + 20 ms) are the outage, and a
        // sleep never ends early.
        let total: Duration = credited.iter().sum();
        assert!(total >= Duration::from_millis(35), "credited {total:?}");
        // A sanity ceiling only: the credits are wall time, so a loaded machine can
        // stretch them, but they cannot be an order of magnitude longer.
        assert!(total < Duration::from_secs(30), "credited {total:?}");
    }

    /// A burst that follows another within the warning interval logs nothing, so
    /// its recovery is silent — but the outage is still credited, and the
    /// connection that ends it is still served.
    #[tokio::test]
    async fn accept_loop_recovers_from_an_unlogged_burst_and_still_credits_it() {
        use crate::daemon::testutil::StubService;
        use tokio::io::AsyncWriteExt;

        let (client_a, server_a) = UnixStream::pair().unwrap();
        let (client_b, server_b) = UnixStream::pair().unwrap();
        // Two single-failure bursts, milliseconds apart: the first logs and the
        // second falls inside the 30s throttle, so it does not.
        let source = ScriptedSource::new(vec![
            Err(emfile()),
            Ok(server_a),
            Err(emfile()),
            Ok(server_b),
        ]);
        let recorder = Arc::new(StubService::new("recorder"));
        let mut registry = ServiceRegistry::new();
        registry.register(recorder.clone());
        let registry = Arc::new(registry);
        let shutdown = CancellationToken::new();
        let mut conns: JoinSet<()> = JoinSet::new();

        let talking = async {
            for client in [client_a, client_b] {
                let (read_half, mut write_half) = client.into_split();
                let mut reader = BufReader::new(read_half);
                write_half.write_all(b"{\"op\":\"ping\"}\n").await.unwrap();
                assert!(read_reply(&mut reader).await.ok);
            }
            shutdown.cancel();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                accept_loop(&source, &registry, &shutdown, &mut conns),
                talking
            )
        })
        .await
        .expect("the loop should serve both connections");

        // Each burst reports its failure and its recovery.
        assert_eq!(recorder.credited().len(), 4, "{:?}", recorder.credited());
    }

    /// A stop request during a long backoff sleep ends the loop at once, rather
    /// than waiting out the delay (which grows to a second).
    #[tokio::test]
    async fn accept_loop_stops_promptly_when_shutdown_arrives_mid_backoff() {
        let errors = (0..32).map(|_| Err(emfile())).collect();
        let source = ScriptedSource::new(errors);
        let registry = worktrees_registry();
        let shutdown = CancellationToken::new();
        let mut conns: JoinSet<()> = JoinSet::new();

        let stopper = shutdown.clone();
        let stop_later = async move {
            // Eight failures take 5+10+…+640 = 1275ms; the ninth sleeps the full
            // 1s ceiling from there until 2275ms, so at 1400ms the loop is
            // mid-sleep with most of that second still to go.
            tokio::time::sleep(Duration::from_millis(1400)).await;
            stopper.cancel();
        };
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                accept_loop(&source, &registry, &shutdown, &mut conns),
                stop_later
            )
        })
        .await
        .expect("shutdown must interrupt the backoff sleep");
        // Interrupted, the loop ends right after the 1400ms stop; waiting the sleep
        // out would take until 2275ms.
        assert!(
            started.elapsed() < Duration::from_millis(1900),
            "shutdown waited out a backoff sleep: {:?}",
            started.elapsed()
        );
    }
}
