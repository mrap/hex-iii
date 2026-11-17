// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use colored::Colorize;
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode},
};
use tokio::{
    process::{Child, Command},
    sync::{Mutex, mpsc},
    time::{Duration, timeout},
};

use crate::workers::shell::{
    config::{ExecConfig, HealthCheck, RestartPolicy, StanzaEnv},
    glob_exec::GlobExec,
};

#[derive(Debug, Clone)]
pub struct Exec {
    exec: Vec<String>,
    glob_exec: Option<GlobExec>,
    child: Arc<Mutex<Option<Child>>>,
    /// Crash-respawn policy for the long-lived (last) command. None = legacy
    /// spawn-once, never respawned.
    restart: Option<RestartPolicy>,
    /// Liveness probe for the long-lived command. None = never probed.
    health: Option<HealthCheck>,
    shutdown_tx: Arc<tokio::sync::watch::Sender<bool>>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    shutdown_called: Arc<AtomicBool>,
    /// Minimum uptime (seconds) before an exit counts as a fresh crash. Tests
    /// shorten it; production keeps HEALTHY_UPTIME_FLOOR_SECS.
    healthy_floor_secs: u64,
    /// Where each spawned process records `{pid, started_unix}` (from
    /// `III_EXEC_PID_DIR`). The host reaps these on its own shutdown and after
    /// a crash: setsid'd daemons outlive an engine that is aborted or killed,
    /// and a hung one ignores the next start's SIGTERM cleanup (hex
    /// foundation-fixes, a voice outage 2026-10-06). None = no records.
    pid_dir: Option<std::path::PathBuf>,
    /// JSONL file that gets one `worker.restart` record per supervisor restart
    /// (from `III_EXEC_RESTART_LOG`): the rule, the probe results behind it,
    /// load1, and uptime. The host tails it into its own telemetry. None = no
    /// record; the stderr line is written either way. (restartwhy1022: the
    /// reason lived only in `tracing` events, which the host never prints.)
    restart_log: Option<std::path::PathBuf>,
    /// The engine-workers.yaml entry name this daemon runs for. Written into
    /// every pid record so a host can tell which stanza owns a pid
    /// (issuerstanza1102). Set by the engine from the entry, never by the
    /// stanza's own config. None only for a hand-built `Exec` in tests.
    stanza: Option<String>,
    /// stanzaenv1117: environment for every command spawned from `exec`.
    env: StanzaEnv,
    /// Test seam: the next N `spawn_single` calls after the first fail with an
    /// io error, to prove the supervisor keeps retrying a failed spawn.
    #[cfg(test)]
    fail_spawns: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    spawn_calls: Arc<std::sync::atomic::AtomicU32>,
    /// Test seam: the first N `spawn_single` calls fail, including the very first.
    #[cfg(test)]
    fail_first_spawns: Arc<std::sync::atomic::AtomicU32>,
}

/// Env var naming the pid record directory (see `Exec::pid_dir`).
pub const PID_DIR_ENV: &str = "III_EXEC_PID_DIR";

/// Env var naming the restart-reason JSONL file (see `Exec::restart_log`).
pub const RESTART_LOG_ENV: &str = "III_EXEC_RESTART_LOG";

/// Floor for `healthy_uptime`, in seconds.
const HEALTHY_UPTIME_FLOOR_SECS: u64 = 10;

const MAX_WATCH_EVENTS: usize = 100;

/// How often the supervisor polls whether the daemon has exited. Detection
/// latency, not a hot loop — try_wait is a non-blocking waitpid(WNOHANG).
const EXIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

impl Exec {
    pub fn new(config: ExecConfig) -> Self {
        tracing::info!("Creating Exec module with config: {:?}", config);

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        Self {
            glob_exec: config.watch.map(GlobExec::new),
            exec: config.exec,
            child: Arc::new(Mutex::new(None::<Child>)),
            restart: config.restart,
            health: config.health,
            shutdown_tx: Arc::new(shutdown_tx),
            shutdown_rx,
            shutdown_called: Arc::new(AtomicBool::new(false)),
            healthy_floor_secs: HEALTHY_UPTIME_FLOOR_SECS,
            pid_dir: std::env::var_os(PID_DIR_ENV)
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from),
            restart_log: std::env::var_os(RESTART_LOG_ENV)
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from),
            stanza: config.stanza,
            env: config.env,
            #[cfg(test)]
            fail_spawns: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            #[cfg(test)]
            spawn_calls: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            #[cfg(test)]
            fail_first_spawns: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        }
    }

    /// Say why the supervisor is restarting the daemon: one `exec::restart`
    /// line on stderr (the host forwards `exec::` lines to its log) and, when
    /// `restart_log` is set, one JSON record. A write failure is reported
    /// loudly and never blocks the restart.
    fn record_restart(
        &self,
        daemon_cmd: &str,
        rule: &str,
        uptime: Duration,
        extra: serde_json::Value,
    ) {
        let record = restart_record(daemon_cmd, rule, uptime, load1(), extra);
        eprintln!("hex harness: exec::restart: {}", restart_line(&record));
        let Some(path) = &self.restart_log else {
            return;
        };
        let res = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .and_then(|mut f| writeln!(f, "{record}"))
            });
        if let Err(e) = res {
            eprintln!(
                "hex harness: exec::restart-log-failed: could not append to {}: {e}",
                path.display()
            );
        }
    }

    /// Record a spawned process for the host's reaper. A write failure is
    /// logged at error level and never stops the spawn: the process runs
    /// either way, it is only harder to reap.
    fn record_pid(&self, pid: u32) {
        let Some(dir) = &self.pid_dir else { return };
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut rec = serde_json::json!({"pid": pid, "started_unix": started});
        if let Some(name) = &self.stanza {
            rec["name"] = serde_json::Value::String(name.clone());
        }
        let body = format!("{rec}\n");
        let path = dir.join(format!("exec-{pid}.json"));
        let tmp = dir.join(format!(".exec-{pid}.json.tmp"));
        let res = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&tmp, body))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = res {
            tracing::error!("exec: could not record pid {pid} in {}: {e}", dir.display());
        }
    }

    /// Remove the record of a child this Exec has reaped (execpidstale1101:
    /// a stale record made a host glob reader report a false NO_RESPAWN). A
    /// missing record is fine; any other failure is logged at error level.
    fn clear_pid(&self, pid: Option<u32>) {
        let (Some(dir), Some(pid)) = (&self.pid_dir, pid) else {
            return;
        };
        let path = dir.join(format!("exec-{pid}.json"));
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::error!("exec: could not remove pid record {}: {e}", path.display()),
        }
    }

    /// Signal all loops in run()/run_pipeline() to stop, then kill the child process.
    pub async fn shutdown(&self) {
        if self.shutdown_called.swap(true, Ordering::SeqCst) {
            return; // Already called
        }
        tracing::info!("ExecModule received shutdown signal, stopping process");
        let _ = self.shutdown_tx.send(true);
        self.stop_process().await;
    }

    pub async fn run(self) -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel::<Event>(MAX_WATCH_EVENTS);
        let mut watcher: RecommendedWatcher;

        if let Some(ref glob_exec) = self.glob_exec {
            tracing::info!("Creating watcher for glob exec: {:?}", glob_exec);

            watcher = Watcher::new(
                move |res| {
                    if let Ok(event) = res {
                        let _ = tx.blocking_send(event);
                    }
                },
                Config::default(),
            )?;

            for root in glob_exec.watch_roots() {
                watcher.watch(
                    Path::new(&root.path),
                    if root.recursive {
                        RecursiveMode::Recursive
                    } else {
                        RecursiveMode::NonRecursive
                    },
                )?;
            }
        }

        let cwd = std::env::current_dir().unwrap_or_default();

        // 🔥 start pipeline
        let mut first_start_failed = false;
        let supervised = self.restart.is_some() || self.health.is_some();
        if let Err(e) = self.run_pipeline().await {
            if !supervised {
                return Err(e);
            }
            // A supervised stanza never gives up: supervise() retries the
            // whole pipeline with backoff (svcdownalert1107).
            tracing::error!("exec first start failed, supervisor will retry: {e}");
            first_start_failed = true;
        } else if supervised
            && !self.exec.is_empty()
            && !*self.shutdown_rx.borrow()
            && self.child.lock().await.is_none()
        {
            // A pre-step exited non-zero: run_pipeline stops there with Ok and
            // no daemon. That is a failed start too (review of c276f912).
            tracing::error!(
                "exec first start left no daemon (a pre-step failed), supervisor will retry"
            );
            first_start_failed = true;
        }

        let mut shutdown_rx = self.shutdown_rx.clone();

        // Supervised daemon: await the long-lived (last) command's exit and
        // probe its health alongside the file-watcher. Without restart/health
        // this block is skipped and the legacy watch/shutdown loop runs as-is.
        if self.restart.is_some() || self.health.is_some() {
            self.supervise(rx, shutdown_rx, &cwd, first_start_failed)
                .await;
            return Ok(());
        }

        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Some(event) if self.should_restart(&event) => {
                            tracing::info!(
                                "File change detected {} → restarting pipeline",
                                event
                                    .paths
                                    .iter()
                                    .map(|p| {
                                        p.strip_prefix(&cwd)
                                            .map(|s| s.to_string_lossy().to_string())
                                            .unwrap_or_else(|_| p.to_string_lossy().to_string())
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ")
                                    .purple()
                            );

                            self.kill_process().await;
                            self.run_pipeline().await?;
                        }
                        Some(_) => continue,
                        None => break,
                    }
                }
                _ = shutdown_rx.changed() => {
                    tracing::info!("ExecModule file watcher shutting down");
                    break;
                }
            }
        }

        Ok(())
    }

    /// Supervise the long-lived (last) command: respawn it on exit (per
    /// `restart`) and probe its liveness (per `health`), while still honoring
    /// file-watch restarts and shutdown. Entered from `run()` only when
    /// `restart` or `health` is configured.
    async fn supervise(
        &self,
        mut rx: mpsc::Receiver<Event>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
        cwd: &Path,
        first_start_failed: bool,
    ) {
        // The daemon is the last pipeline command (already spawned by
        // run_pipeline, sitting in self.child). Respawns re-run ONLY this
        // command — earlier pipeline steps (e.g. a `pkill` cleanup) ran once at
        // startup and are not repeated on each crash. They do re-run when a start
        // or a file-watch restart left no daemon, so they must be idempotent.
        let daemon_cmd = match self.exec.last() {
            Some(cmd) => cmd.clone(),
            None => {
                // Nothing long-lived to supervise; just wait for shutdown.
                let _ = shutdown_rx.changed().await;
                self.stop_process().await;
                return;
            }
        };

        // The daemon stays in self.child (run_pipeline left it there) so the
        // existing stop_process/kill_process/shutdown paths can always reap it.
        // We detect its exit by polling try_wait rather than owning the Child —
        // owning it would leave it unreapable by those paths for its whole life
        // (a shutdown-orphan: a setsid'd daemon left holding its port).
        let (init_backoff, max_backoff) = self
            .restart
            .as_ref()
            .map(|r| (r.backoff_secs, r.max_backoff_secs))
            .unwrap_or((0, 0));
        let mut backoff = init_backoff;
        // When the current daemon process started; a long healthy run resets the
        // crash backoff (see plan_restart).
        let mut started_at = std::time::Instant::now();

        let mut health_timer = self.health.as_ref().map(|h| {
            let mut iv = tokio::time::interval(Duration::from_secs(h.interval_secs.max(1)));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            iv
        });
        // The first interval tick fires immediately; consume it so the daemon
        // gets one interval to come up before the first probe.
        if let Some(iv) = health_timer.as_mut() {
            iv.tick().await;
        }
        let mut health_failures: u32 = 0;
        // Set when a respawn could not start the process: the time of the next
        // attempt. The supervisor keeps trying with doubling backoff, never
        // gives up (svcdownalert1107: a failed spawn used to leave no child and
        // nothing to notice it).
        let mut retry_spawn_at: Option<std::time::Instant> = None;
        // True when the retry must re-run the whole pipeline (first start or a
        // file-watch restart failed) rather than only the daemon command.
        let mut retry_full_pipeline = false;
        if first_start_failed {
            retry_spawn_at = Some(self.note_spawn_failure(&daemon_cmd, &mut backoff));
            retry_full_pipeline = true;
        }
        // Results of the probes in the current failure streak, oldest first.
        let mut failed_probes: Vec<String> = Vec::new();

        let mut exit_poll = tokio::time::interval(EXIT_POLL_INTERVAL);
        exit_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        exit_poll.tick().await; // consume the immediate first tick

        loop {
            tokio::select! {
                // 1. Poll whether the daemon exited on its own.
                _ = exit_poll.tick() => {
                    if let Some(status) = self.take_if_exited().await {
                        let on_crash = self.restart.as_ref().is_some_and(|r| r.on_crash);
                        if !on_crash {
                            tracing::warn!(
                                "exec daemon '{}' exited ({:?}); no restart.on_crash — left down",
                                daemon_cmd, status
                            );
                            continue;
                        }
                        let plan = plan_restart(
                            backoff,
                            init_backoff,
                            max_backoff,
                            started_at.elapsed(),
                            self.healthy_floor_secs,
                            &status,
                        );
                        tracing::error!(
                            "exec daemon '{}' exited ({:?}) after {}s up; respawning after {}s backoff",
                            daemon_cmd, status, started_at.elapsed().as_secs(), plan.wait_secs
                        );
                        self.record_restart(
                            &daemon_cmd,
                            "exit",
                            started_at.elapsed(),
                            serde_json::json!({
                                "exit_code": status.code(),
                                "exit_status": status.to_string(),
                                "backoff_s": plan.wait_secs,
                            }),
                        );
                        if plan.wait_secs > 0 {
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_secs(plan.wait_secs)) => {}
                                _ = shutdown_rx.changed() => { self.stop_process().await; return; }
                            }
                        }
                        backoff = plan.next_backoff;
                        if let Some(child) = self.respawn(&daemon_cmd).await {
                            *self.child.lock().await = Some(child);
                        } else {
                            retry_spawn_at = Some(self.note_spawn_failure(&daemon_cmd, &mut backoff));
                        }
                        started_at = std::time::Instant::now();
                        reset_probe_timer(&mut health_timer);
                        health_failures = 0;
                        failed_probes.clear();
                    } else if let Some(at) = retry_spawn_at
                        && std::time::Instant::now() >= at
                        && self.child.lock().await.is_none()
                    {
                        // An earlier start failed: try again.
                        let started = if retry_full_pipeline {
                            if let Err(e) = self.run_pipeline().await {
                                tracing::error!("pipeline retry failed: {e}");
                            }
                            self.child.lock().await.is_some()
                        } else if let Some(child) = self.respawn(&daemon_cmd).await {
                            *self.child.lock().await = Some(child);
                            true
                        } else {
                            false
                        };
                        if started {
                            retry_spawn_at = None;
                            retry_full_pipeline = false;
                            started_at = std::time::Instant::now();
                            reset_probe_timer(&mut health_timer);
                        } else {
                            retry_spawn_at = Some(self.note_spawn_failure(&daemon_cmd, &mut backoff));
                        }
                    }
                }
                // 2. Health probe tick.
                _ = tick_opt(&mut health_timer) => {
                    if retry_spawn_at.is_some() && self.child.lock().await.is_none() {
                        // No process to probe; the retry timer owns the restart.
                    } else if let Some(h) = &self.health {
                        let outcome = probe_health(h).await;
                        if outcome.is_ok() {
                            health_failures = 0;
                            failed_probes.clear();
                        } else {
                            health_failures += 1;
                            failed_probes.push(outcome.to_string());
                            tracing::warn!(
                                "exec daemon '{}' health probe failed ({}/{})",
                                daemon_cmd, health_failures, h.failure_threshold
                            );
                            if health_failures >= h.failure_threshold {
                                tracing::error!(
                                    "exec daemon '{}' failed {} health probes; killing + respawning",
                                    daemon_cmd, h.failure_threshold
                                );
                                self.record_restart(
                                    &daemon_cmd,
                                    "health_probe",
                                    started_at.elapsed(),
                                    serde_json::json!({
                                        "last_probes": failed_probes,
                                        "interval_s": h.interval_secs,
                                        "threshold": h.failure_threshold,
                                    }),
                                );
                                failed_probes.clear();
                                self.kill_process().await;
                                if let Some(child) = self.respawn(&daemon_cmd).await {
                                    *self.child.lock().await = Some(child);
                                    retry_spawn_at = None;
                                    retry_full_pipeline = false;
                                } else {
                                    retry_spawn_at = Some(self.note_spawn_failure(&daemon_cmd, &mut backoff));
                                }
                                started_at = std::time::Instant::now();
                                reset_probe_timer(&mut health_timer);
                                health_failures = 0;
                            }
                        }
                    }
                }
                // 3. File change (watch) — restart the whole pipeline, as before.
                event = rx.recv(), if self.glob_exec.is_some() => {
                    if let Some(event) = event
                        && self.should_restart(&event)
                    {
                        tracing::info!(
                            "File change detected {} → restarting pipeline",
                            event
                                .paths
                                .iter()
                                .map(|p| {
                                    p.strip_prefix(cwd)
                                        .map(|s| s.to_string_lossy().to_string())
                                        .unwrap_or_else(|_| p.to_string_lossy().to_string())
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                                .purple()
                        );
                        self.record_restart(
                            &daemon_cmd,
                            "file_watch",
                            started_at.elapsed(),
                            serde_json::json!({
                                "paths": event.paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
                            }),
                        );
                        self.kill_process().await;
                        if let Err(e) = self.run_pipeline().await {
                            tracing::error!("pipeline restart failed: {e}");
                        }
                        backoff = init_backoff;
                        if self.child.lock().await.is_some() {
                            retry_spawn_at = None;
                            retry_full_pipeline = false;
                        } else {
                            retry_spawn_at = Some(self.note_spawn_failure(&daemon_cmd, &mut backoff));
                            retry_full_pipeline = true;
                        }
                        started_at = std::time::Instant::now();
                        reset_probe_timer(&mut health_timer);
                        health_failures = 0;
                        failed_probes.clear();
                    }
                }
                // 4. Shutdown.
                _ = shutdown_rx.changed() => {
                    self.stop_process().await;
                    return;
                }
            }
        }
    }

    /// If the daemon has exited, reap it, clear self.child, and return its
    /// status. If it is still running, leave it in place and return None. The
    /// lock is held only for a non-blocking try_wait — never across an await —
    /// so stop_process/kill_process stay responsive, and a reaped pid never
    /// lingers in self.child (which could otherwise SIGKILL a recycled pid).
    async fn take_if_exited(&self) -> Option<std::process::ExitStatus> {
        let mut guard = self.child.lock().await;
        match guard.take() {
            // tokio forgets the id once the child is reaped, so read it first.
            Some(mut child) => match (child.id(), child.try_wait()) {
                (pid, Ok(Some(status))) => {
                    // exited & reaped; leave slot empty
                    self.clear_pid(pid);
                    Some(status)
                }
                (_, Ok(None)) => {
                    *guard = Some(child); // still running; put it back
                    None
                }
                (_, Err(e)) => {
                    tracing::warn!("try_wait on exec daemon failed: {e}");
                    *guard = Some(child);
                    None
                }
            },
            None => None,
        }
    }

    /// A respawn failed to start the process. Write the `spawn_failed` restart
    /// row (so the failure shows in the restart log and telemetry), grow the
    /// delay, and return when to try again. The delay never stops growing past
    /// the cap and the caller never stops retrying.
    fn note_spawn_failure(&self, daemon_cmd: &str, backoff: &mut u64) -> std::time::Instant {
        let init = self.restart.as_ref().map_or(0, |r| r.backoff_secs);
        let max = self.restart.as_ref().map_or(0, |r| r.max_backoff_secs);
        let (wait, next) = spawn_retry_delay(*backoff, init, max);
        self.record_restart(
            daemon_cmd,
            "spawn_failed",
            Duration::ZERO,
            serde_json::json!({ "backoff_s": wait }),
        );
        *backoff = next;
        std::time::Instant::now() + Duration::from_secs(wait)
    }

    /// Returns the new child, or None on spawn failure (loudly logged; the
    /// supervisor retries with backoff, see `note_spawn_failure`).
    async fn respawn(&self, command: &str) -> Option<Child> {
        match self.spawn_single(command) {
            Ok(child) => {
                tracing::info!("exec daemon respawned: {}", command.purple());
                Some(child)
            }
            Err(e) => {
                tracing::error!("failed to respawn exec daemon '{}': {e}", command);
                None
            }
        }
    }

    async fn run_pipeline(&self) -> Result<()> {
        if self.exec.is_empty() {
            return Ok(());
        }

        let mut shutdown_rx = self.shutdown_rx.clone();

        let last_idx = self.exec.len() - 1;
        for (idx, cmd) in self.exec.iter().enumerate() {
            let spawned = self.spawn_single(cmd)?;
            *self.child.lock().await = Some(spawned);

            if idx < last_idx {
                // Take child out of the mutex so we don't hold the lock during wait.
                // This allows stop_process()/shutdown() to proceed if called concurrently.
                let mut child = self.child.lock().await.take().unwrap();
                let step_pid = child.id();

                // Wait for command to finish OR shutdown signal
                let status = tokio::select! {
                    status = child.wait() => status?,
                    _ = shutdown_rx.changed() => {
                        tracing::info!("Pipeline interrupted by shutdown signal");
                        // Put child back and kill it — shutdown() may have already
                        // called stop_process() while the child was extracted, finding
                        // None. We must kill it ourselves to avoid orphaning.
                        *self.child.lock().await = Some(child);
                        self.stop_process().await;
                        return Ok(());
                    }
                };

                self.clear_pid(step_pid);
                if !status.success() {
                    tracing::error!("Pipeline step failed, aborting pipeline");
                    break;
                }
            }
        }

        Ok(())
    }

    fn spawn_single(&self, command: &str) -> Result<Child> {
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            let n = self.spawn_calls.fetch_add(1, SeqCst);
            let first_left = self.fail_first_spawns.load(SeqCst);
            if first_left > 0 {
                self.fail_first_spawns.store(first_left - 1, SeqCst);
                anyhow::bail!("injected first-spawn failure");
            }
            let left = self.fail_spawns.load(SeqCst);
            if n >= 1 && left > 0 {
                self.fail_spawns.store(left - 1, SeqCst);
                anyhow::bail!("injected spawn failure");
            }
        }
        tracing::info!("Starting process: {}", command.purple());

        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.arg("-c").arg(command);
            c.stdout(Stdio::inherit()).stderr(Stdio::inherit());

            // We need to detach from the current process
            // To coordinate process termination properly
            unsafe {
                c.pre_exec(|| {
                    nix::unistd::setsid()
                        .map_err(|e| std::io::Error::other(format!("setsid failed: {e}")))?;
                    Ok(())
                });
            }
            c
        };

        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(command);
            c.stdout(Stdio::inherit()).stderr(Stdio::inherit());

            // On Windows, create a new process group for easier termination of child process
            c.creation_flags(winapi::um::winbase::CREATE_NEW_PROCESS_GROUP);

            c
        };

        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        // stanzaenv1117: this stanza's own env, for this child only.
        cmd.envs(self.env.iter());

        let child = cmd.spawn()?;
        if let Some(pid) = child.id() {
            self.record_pid(pid);
        }
        Ok(child)
    }

    fn should_restart(&self, event: &Event) -> bool {
        let cwd = std::env::current_dir().unwrap_or_default();
        let is_valid_event = matches!(
            event.kind,
            EventKind::Create(CreateKind::File)
                | EventKind::Modify(ModifyKind::Data(DataChange::Content))
                | EventKind::Modify(ModifyKind::Name(RenameMode::Any))
                | EventKind::Remove(RemoveKind::File)
        );

        if !is_valid_event {
            return false;
        }

        if let Some(ref glob_exec) = self.glob_exec {
            return event
                .paths
                .iter()
                .any(|path| glob_exec.should_trigger(path.strip_prefix(&cwd).unwrap_or(path)));
        }

        false
    }

    pub async fn stop_process(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let pid = child.id();
            #[cfg(not(windows))]
            let pgid = pid.map(|id| nix::unistd::Pid::from_raw(id as i32));

            #[cfg(not(windows))]
            if let Some(pgid) = pgid {
                // 1️⃣ Ask the whole process group politely
                let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGTERM);
            }

            #[cfg(windows)]
            {
                use winapi::{
                    shared::minwindef::{FALSE, TRUE},
                    um::{
                        consoleapi::SetConsoleCtrlHandler,
                        wincon::{
                            AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
                        },
                    },
                };

                if let Some(pid) = child.id() {
                    unsafe {
                        if AttachConsole(pid) != 0 {
                            SetConsoleCtrlHandler(None, TRUE);
                            GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0);
                            SetConsoleCtrlHandler(None, FALSE);
                            FreeConsole();
                        }
                    }
                }
            }

            // 2️⃣ Wait a bit
            let exited = timeout(Duration::from_secs(3), child.wait()).await;

            // Only a confirmed reap clears the record; a child whose wait
            // failed may still run, and the host reaper needs its record.
            let mut reaped = matches!(exited, Ok(Ok(_)));
            if exited.is_err() {
                // 3️⃣ Force kill the entire process group
                tracing::warn!("Process did not exit gracefully, killing");
                #[cfg(not(windows))]
                if let Some(pgid) = pgid {
                    let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
                }
                #[cfg(windows)]
                {
                    let _ = child.kill().await;
                }

                // Reap the child to avoid zombie processes
                reaped = child.wait().await.is_ok();
            }
            if reaped {
                self.clear_pid(pid);
            } else {
                tracing::error!("exec: child {pid:?} not confirmed reaped; keeping its pid record");
            }
        }
    }

    async fn kill_process(&self) {
        if let Some(mut proc) = self.child.lock().await.take() {
            let pid = proc.id();
            #[cfg(not(windows))]
            {
                if let Some(id) = proc.id() {
                    let pgid = nix::unistd::Pid::from_raw(id as i32);
                    if let Err(err) =
                        nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL)
                    {
                        tracing::error!("Failed to kill process group: {:?}", err);
                    } else {
                        tracing::debug!("Process group killed");
                    }
                }
            }

            #[cfg(windows)]
            {
                if let Err(err) = proc.kill().await {
                    tracing::error!("Failed to kill process: {:?}", err);
                } else {
                    tracing::debug!("Process killed");
                }
            }

            // Reap the direct child to avoid zombies
            match proc.wait().await {
                Ok(_) => self.clear_pid(pid),
                Err(e) => tracing::error!(
                    "exec: wait on killed child {pid:?} failed ({e}); keeping its pid record"
                ),
            }
        }
    }
}

/// Tick the interval when present; otherwise never resolve.
/// A new daemon gets the same full interval before its first probe that the
/// first start gets. Without this the timer keeps its old schedule across the
/// restart, and a tick that came due during the backoff or the probe run hits
/// the new process at once (probegrace1113).
fn reset_probe_timer(timer: &mut Option<tokio::time::Interval>) {
    if let Some(iv) = timer {
        iv.reset();
    }
}

async fn tick_opt(timer: &mut Option<tokio::time::Interval>) {
    match timer {
        Some(iv) => {
            iv.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Longest wait between spawn retries when the config sets no cap.
const MAX_SPAWN_RETRY_SECS: u64 = 300;

/// Wait before the next spawn retry, and the delay to carry forward. The wait
/// is at least 1 s (no hot loop on a zero backoff) and never exceeds the cap
/// (the configured max, or 300 s when the config sets none).
fn spawn_retry_delay(backoff: u64, initial: u64, max: u64) -> (u64, u64) {
    let cap = if max == 0 {
        MAX_SPAWN_RETRY_SECS
    } else {
        max.max(1)
    };
    let wait = (if backoff == 0 { initial } else { backoff }).clamp(1, cap);
    (wait, wait.saturating_mul(2).min(cap))
}

/// Next exponential backoff: double the current delay, clamped to
/// `max_backoff` (0 = no cap). A zero current value falls back to `initial`
/// so a `backoff_secs: 0` config keeps respawning promptly.
fn next_backoff(current: u64, initial: u64, max: u64) -> u64 {
    let base = if current == 0 { initial } else { current };
    let doubled = base.saturating_mul(2);
    if max == 0 { doubled } else { doubled.min(max) }
}

/// What the supervisor does after the daemon exits: how long to wait before the
/// respawn, and the delay to carry into the next exit.
#[derive(Debug, PartialEq, Eq)]
struct RestartPlan {
    wait_secs: u64,
    next_backoff: u64,
}

/// A daemon must stay up at least this long before its next exit counts as a
/// fresh crash. At least `floor` (10 s in production), the backoff cap, and the current wait (which
/// matters when the cap is 0 = uncapped), so it has to outlive its own wait.
fn healthy_uptime(floor: u64, initial: u64, max: u64, current: u64) -> Duration {
    Duration::from_secs(floor.max(initial).max(max).max(current))
}

/// True when the daemon was stopped by SIGTERM (a deploy or `pkill`), either
/// killed by the signal or as a shell that reports exit 143.
fn is_sigterm_exit(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(15) || status.code() == Some(143)
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        false
    }
}

/// Decide the respawn wait. After a healthy run the streak starts over at the
/// initial delay, and a SIGTERM exit (a deploy) does not grow it. A quick exit,
/// SIGTERM or not, keeps the exponential growth so a flapping daemon backs off.
fn plan_restart(
    backoff: u64,
    initial: u64,
    max: u64,
    uptime: Duration,
    floor: u64,
    status: &std::process::ExitStatus,
) -> RestartPlan {
    let healthy = uptime >= healthy_uptime(floor, initial, max, backoff);
    if healthy && is_sigterm_exit(status) {
        return RestartPlan {
            wait_secs: initial,
            next_backoff: initial,
        };
    }
    let wait_secs = if healthy { initial } else { backoff };
    RestartPlan {
        wait_secs,
        next_backoff: next_backoff(wait_secs, initial, max),
    }
}

/// Result of one liveness probe. `Display` is the text recorded in a
/// `worker.restart` record, so a reader can tell a hung daemon (HTTP 500,
/// exit 7) from a starved probe (timeout).
#[derive(Debug, Clone, PartialEq)]
enum ProbeOutcome {
    Healthy,
    Exit(Option<i32>),
    SpawnError(String),
    HttpStatus(u16),
    RequestError(String),
    Timeout(u64),
}

impl ProbeOutcome {
    fn is_ok(&self) -> bool {
        matches!(self, ProbeOutcome::Healthy)
    }
}

impl std::fmt::Display for ProbeOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeOutcome::Healthy => write!(f, "ok"),
            ProbeOutcome::Exit(Some(code)) => write!(f, "exit {code}"),
            ProbeOutcome::Exit(None) => write!(f, "killed by signal"),
            ProbeOutcome::SpawnError(e) => write!(f, "spawn error: {e}"),
            ProbeOutcome::HttpStatus(code) => write!(f, "http {code}"),
            ProbeOutcome::RequestError(e) => write!(f, "request error: {e}"),
            ProbeOutcome::Timeout(secs) => write!(f, "timeout after {secs}s"),
        }
    }
}

/// Liveness probe: `command` (exit 0 = healthy) takes precedence over `url`
/// (HTTP 2xx = healthy). No probe configured → considered healthy.
async fn probe_health(health: &HealthCheck) -> ProbeOutcome {
    let secs = health.timeout_secs.max(1);
    let budget = Duration::from_secs(secs);
    if let Some(cmd) = &health.command {
        let fut = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .kill_on_drop(true)
            .status();
        return match timeout(budget, fut).await {
            Err(_) => ProbeOutcome::Timeout(secs),
            Ok(Err(e)) => ProbeOutcome::SpawnError(e.to_string()),
            Ok(Ok(status)) if status.success() => ProbeOutcome::Healthy,
            Ok(Ok(status)) => ProbeOutcome::Exit(status.code()),
        };
    }
    if let Some(url) = &health.url {
        let fut = reqwest::get(url.as_str());
        return match timeout(budget, fut).await {
            Err(_) => ProbeOutcome::Timeout(secs),
            Ok(Err(e)) => ProbeOutcome::RequestError(e.to_string()),
            Ok(Ok(resp)) if resp.status().is_success() => ProbeOutcome::Healthy,
            Ok(Ok(resp)) => ProbeOutcome::HttpStatus(resp.status().as_u16()),
        };
    }
    ProbeOutcome::Healthy
}

/// One-minute load average, or None where the OS does not report it.
fn load1() -> Option<f64> {
    #[cfg(unix)]
    {
        let mut avg = [0f64; 1];
        // SAFETY: `avg` holds the one f64 that getloadavg(.., 1) writes.
        let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
        (n == 1).then_some(avg[0])
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Build the `worker.restart` record. `extra` must be a JSON object; its keys
/// are merged in next to the common fields.
fn restart_record(
    daemon_cmd: &str,
    rule: &str,
    uptime: Duration,
    load1: Option<f64>,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut record = serde_json::json!({
        "event": "worker.restart",
        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "worker": daemon_cmd,
        "rule": rule,
        "uptime_s": uptime.as_secs(),
        "load1": load1,
    });
    if let (Some(base), serde_json::Value::Object(more)) = (record.as_object_mut(), extra) {
        base.extend(more);
    }
    record
}

/// The same record as `key=value` pairs on one line, for the host log.
fn restart_line(record: &serde_json::Value) -> String {
    let mut out = Vec::new();
    if let Some(map) = record.as_object() {
        for (k, v) in map {
            if k != "event" {
                out.push(format!("{k}={v}"));
            }
        }
    }
    out.join(" ")
}

#[cfg(test)]
#[cfg(not(windows))]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    fn temp_repo_dir(name: &str) -> PathBuf {
        std::env::current_dir()
            .expect("current dir")
            .join(format!(".tmp-{name}-{}", uuid::Uuid::new_v4()))
    }

    /// Spawns `sh -c "sleep 300 & sleep 300 & wait"` via Exec,
    /// calls stop_process(), and asserts all processes in the group are dead.
    #[tokio::test]
    async fn stop_process_kills_entire_process_group() {
        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300 & sleep 300 & wait".to_string()],
            ..Default::default()
        });

        // Spawn the process (sh -c "sleep 300 & sleep 300 & wait")
        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let child_pid = child.id().unwrap() as i32;
        *exec.child.lock().await = Some(child);

        // Give children time to spawn
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Collect all PIDs in the process group (PGID = child_pid due to setsid)
        let pids_before: Vec<i32> = get_pids_in_group(child_pid);
        assert!(
            pids_before.len() >= 2,
            "expected at least 2 processes in group, got {:?}",
            pids_before
        );

        // Kill via stop_process
        exec.stop_process().await;

        // Give OS time to reap
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Verify all processes in the group are dead
        let pids_after: Vec<i32> = get_pids_in_group(child_pid);
        assert!(
            pids_after.is_empty(),
            "orphaned processes remain in group {}: {:?}",
            child_pid,
            pids_after
        );
    }

    /// foundation-fixes 2026-10-06 (a voice outage): every spawn,
    /// first or respawn, leaves a pid record the host can reap after the
    /// engine is aborted or killed.
    /// issuerstanza1102: a pid record names the stanza that spawned it, so a
    /// host can ask "which pid is hex-voice-server's" and not guess by
    /// command line. A hand-built Exec with no stanza writes no `name` key
    /// (a reader refuses such a record).
    #[tokio::test]
    async fn pid_record_names_the_stanza_that_spawned_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300".to_string()],
            stanza: Some("hex-voice-server".to_string()),
            ..Default::default()
        });
        exec.pid_dir = Some(dir.clone());
        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let pid = child.id().unwrap();
        let rec: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dir.join(format!("exec-{pid}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(rec["name"], "hex-voice-server", "{rec}");
        assert_eq!(rec["pid"], pid);
        assert!(rec["started_unix"].as_u64().is_some(), "{rec}");
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    #[tokio::test]
    async fn pid_record_without_a_stanza_has_no_name_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300".to_string()],
            ..Default::default()
        });
        exec.pid_dir = Some(dir.clone());
        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let pid = child.id().unwrap();
        let rec: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dir.join(format!("exec-{pid}.json"))).unwrap(),
        )
        .unwrap();
        assert!(rec.get("name").is_none(), "{rec}");
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    #[tokio::test]
    async fn every_spawn_records_its_pid_for_the_host_reaper() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300".to_string()],
            ..Default::default()
        });
        exec.pid_dir = Some(dir.clone());
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let first = exec.spawn_single(&exec.exec[0]).unwrap();
        let second = exec.respawn(&exec.exec[0]).await.unwrap();
        for child in [&first, &second] {
            let pid = child.id().unwrap();
            let rec: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(dir.join(format!("exec-{pid}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(rec["pid"], pid);
            let started = rec["started_unix"].as_u64().unwrap();
            assert!(started >= before && started <= before + 5, "{rec}");
        }
        for child in [first, second] {
            let pid = child.id().unwrap() as i32;
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// execpidstale1101 (concierge-bridge, 11-01): a child this Exec reaped
    /// left its exec-<pid>.json behind, so a host glob read a dead pid and
    /// reported a false NO_RESPAWN. Every reap path removes the record.
    #[tokio::test]
    async fn reaped_child_leaves_no_pid_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300".to_string()],
            ..Default::default()
        });
        exec.pid_dir = Some(dir.clone());
        let rec = |pid: u32| dir.join(format!("exec-{pid}.json"));

        // Crash path: the daemon exits by itself and the supervisor reaps it.
        let quick = exec.spawn_single("exit 3").unwrap();
        let pid = quick.id().unwrap();
        *exec.child.lock().await = Some(quick);
        assert!(rec(pid).exists());
        let mut status = None;
        for _ in 0..50 {
            status = exec.take_if_exited().await;
            if status.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(status.is_some(), "child never reaped");
        assert!(!rec(pid).exists(), "crash path left {}", rec(pid).display());

        // Kill path (file change and health restarts).
        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let pid = child.id().unwrap();
        *exec.child.lock().await = Some(child);
        exec.kill_process().await;
        assert!(!rec(pid).exists(), "kill path left {}", rec(pid).display());

        // Stop path (shutdown).
        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let pid = child.id().unwrap();
        *exec.child.lock().await = Some(child);
        exec.stop_process().await;
        assert!(!rec(pid).exists(), "stop path left {}", rec(pid).display());
    }

    /// A pipeline step that finishes removes its own record too.
    #[tokio::test]
    async fn finished_pipeline_step_leaves_no_pid_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["true".to_string(), "sleep 300".to_string()],
            ..Default::default()
        });
        exec.pid_dir = Some(dir.clone());
        exec.run_pipeline().await.unwrap();
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("exec-"))
            .collect();
        assert_eq!(
            left.len(),
            1,
            "only the running last step keeps a record: {left:?}"
        );
        exec.kill_process().await;
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// Same test but for kill_process() (the file-change restart path).
    #[tokio::test]
    async fn kill_process_kills_entire_process_group() {
        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300 & sleep 300 & wait".to_string()],
            ..Default::default()
        });

        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let child_pid = child.id().unwrap() as i32;
        *exec.child.lock().await = Some(child);

        tokio::time::sleep(Duration::from_millis(200)).await;

        let pids_before: Vec<i32> = get_pids_in_group(child_pid);
        assert!(
            pids_before.len() >= 2,
            "expected at least 2 processes in group, got {:?}",
            pids_before
        );

        exec.kill_process().await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        let pids_after: Vec<i32> = get_pids_in_group(child_pid);
        assert!(
            pids_after.is_empty(),
            "orphaned processes remain in group {}: {:?}",
            child_pid,
            pids_after
        );
    }

    /// Verifies that stop_process() reaps the child after SIGKILL (no zombie left).
    /// Uses a process that traps SIGTERM so the graceful path always times out.
    #[tokio::test]
    async fn stop_process_reaps_child_after_sigkill() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["trap '' TERM; sleep 300".to_string()],
            ..Default::default()
        });
        // execpidstale1101: the forced (SIGKILL) stop path clears its record too.
        exec.pid_dir = Some(tmp.path().to_path_buf());

        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        let child_pid = child.id().unwrap() as i32;
        *exec.child.lock().await = Some(child);

        tokio::time::sleep(Duration::from_millis(200)).await;

        // stop_process sends SIGTERM, waits 3s, then SIGKILL
        exec.stop_process().await;

        // After stop_process returns, the child should be fully reaped (no zombie)
        tokio::time::sleep(Duration::from_millis(200)).await;

        let pids_after: Vec<i32> = get_pids_in_group(child_pid);
        assert!(
            pids_after.is_empty(),
            "zombie or orphaned processes remain in group {}: {:?}",
            child_pid,
            pids_after
        );
        let rec = tmp.path().join(format!("exec-{child_pid}.json"));
        assert!(!rec.exists(), "SIGKILL path left {}", rec.display());
    }

    /// Calling shutdown() twice must not panic or error.
    #[tokio::test]
    async fn shutdown_is_idempotent() {
        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec!["sleep 300".to_string()],
            ..Default::default()
        });

        let child = exec.spawn_single(&exec.exec[0]).unwrap();
        *exec.child.lock().await = Some(child);

        tokio::time::sleep(Duration::from_millis(200)).await;

        // First shutdown
        exec.shutdown().await;
        // Second shutdown — must not panic
        exec.shutdown().await;
    }

    /// restart.on_crash respawns the long-lived command when it exits. The
    /// daemon appends a line on each spawn and exits immediately; after a brief
    /// window the marker must show multiple spawns.
    #[tokio::test]
    async fn restart_on_crash_respawns_the_daemon() {
        let dir = temp_repo_dir("shell-exec-respawn");
        fs::create_dir_all(&dir).expect("create temp dir");
        let marker = dir.join("spawns.log");

        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![format!("echo x >> {}; exit 1", marker.display())],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 0,
                max_backoff_secs: 0,
            }),
            health: None,
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });

        // Several poll intervals (EXIT_POLL_INTERVAL = 200ms) worth of crashes.
        tokio::time::sleep(Duration::from_millis(900)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let spawns = fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .count();
        assert!(
            spawns >= 2,
            "daemon should have respawned, saw {spawns} spawn(s)"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// stanzaenv1117: the stanza's `env` reaches every command spawned from its
    /// `exec` list (a pre-step and the long-lived command), and neither the
    /// Exec's Debug (the "Creating Exec module" log line) nor a pid record
    /// holds the value. Made-up value.
    #[tokio::test]
    async fn stanzaenv1117_exec_children_see_the_stanza_env() {
        let value = "made-up-exec-env-value-3d9f"; // FIXTURE-NOT-A-SECRET
        let tmp = tempfile::tempdir().expect("tempdir");
        let pre = tmp.path().join("pre.out");
        let long = tmp.path().join("long.out");
        let pids = tmp.path().join("pids");
        fs::create_dir_all(&pids).unwrap();
        let mut env = std::collections::BTreeMap::new();
        env.insert("HEX_STANZA_TEST".to_string(), value.to_string());
        let mut exec = Exec::new(ExecConfig {
            exec: vec![
                format!("printf %s \"$HEX_STANZA_TEST\" > {}", pre.display()),
                format!(
                    "printf %s \"$HEX_STANZA_TEST\" > {}; sleep 300",
                    long.display()
                ),
            ],
            env: StanzaEnv(env),
            stanza: Some("proto-stanza".to_string()),
            ..Default::default()
        });
        exec.pid_dir = Some(pids.clone());
        // Kill every group this test spawned, even if an assertion fails
        // first: the long-lived command sleeps 300 s.
        struct KillGroups(PathBuf);
        impl Drop for KillGroups {
            fn drop(&mut self) {
                for rec in fs::read_dir(&self.0).into_iter().flatten().flatten() {
                    let pid = fs::read_to_string(rec.path())
                        .ok()
                        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
                        .and_then(|v| v["pid"].as_i64());
                    if let Some(pid) = pid {
                        let _ = nix::sys::signal::killpg(
                            nix::unistd::Pid::from_raw(pid as i32),
                            nix::sys::signal::Signal::SIGKILL,
                        );
                    }
                }
            }
        }
        let _kill = KillGroups(pids.clone());
        let debug = format!("{exec:?}");
        assert!(
            !debug.contains(value),
            "Exec Debug shows the value: {debug}"
        );
        assert!(
            std::env::var_os("HEX_STANZA_TEST").is_none(),
            "the engine's own env holds the stanza variable"
        );
        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !(long.exists() && fs::read_to_string(&long).unwrap_or_default() == value) {
            assert!(
                std::time::Instant::now() < deadline,
                "the long-lived command never saw the env"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(fs::read_to_string(&pre).unwrap(), value, "pre-step env");
        for rec in fs::read_dir(&pids).unwrap() {
            let body = fs::read_to_string(rec.unwrap().path()).unwrap();
            assert!(!body.contains(value), "a pid record holds the value");
        }
        exec.shutdown().await;
        let _ = runner.await;
    }

    /// A respawn whose spawn fails must be retried with backoff, never dropped.
    /// Before the fix the supervisor kept running with no child and no probe,
    /// so a failed spawn left the service down forever.
    #[tokio::test]
    async fn failed_respawn_is_retried_until_it_starts() {
        let dir = temp_repo_dir("shell-exec-spawnfail");
        fs::create_dir_all(&dir).expect("create temp dir");
        let marker = dir.join("spawns.log");
        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![format!("echo x >> {}; exit 1", marker.display())],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 1,
                max_backoff_secs: 2,
            }),
            health: None,
        });
        let mut exec = exec;
        exec.healthy_floor_secs = 0;
        // First spawn works and exits 1; the next three spawns fail.
        exec.fail_spawns
            .store(3, std::sync::atomic::Ordering::SeqCst);
        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let count = || {
            fs::read_to_string(&marker)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while count() < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let spawns = count();
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");
        assert!(
            spawns >= 2,
            "supervisor gave up after a failed spawn: {spawns} start(s)"
        );
        fs::remove_dir_all(dir).ok();
    }

    /// Review finding on 3ecff4c2: a zero backoff made the spawn retry fire on
    /// every 200 ms poll tick, and max 0 let the delay grow without a bound.
    #[test]
    fn spawn_retry_delay_is_floored_and_capped() {
        // zero config: floor of 1 s, never a hot loop
        assert_eq!(spawn_retry_delay(0, 0, 0), (1, 2));
        // doubling keeps going to the default cap, then stops there
        assert_eq!(spawn_retry_delay(200, 5, 0), (200, 300));
        assert_eq!(spawn_retry_delay(300, 5, 0), (300, 300));
        assert_eq!(spawn_retry_delay(u64::MAX, 5, 0), (300, 300));
        // an explicit cap wins
        assert_eq!(spawn_retry_delay(4, 1, 4), (4, 4));
    }

    /// Review finding on 3ecff4c2: when the very first spawn failed, run()
    /// returned an error, nothing restarted the worker, and the stanza stayed
    /// down with no retry. A supervised stanza must keep retrying instead.
    #[tokio::test]
    async fn failed_first_spawn_is_retried_for_supervised_stanza() {
        let dir = temp_repo_dir("shell-exec-firstspawnfail");
        fs::create_dir_all(&dir).expect("create temp dir");
        let marker = dir.join("spawns.log");
        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![format!("echo x >> {}; sleep 30", marker.display())],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 1,
                max_backoff_secs: 2,
            }),
            health: None,
        });
        exec.healthy_floor_secs = 0;
        exec.fail_first_spawns
            .store(2, std::sync::atomic::Ordering::SeqCst);
        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !marker.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let started = marker.exists();
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");
        assert!(started, "stanza never started after a failed first spawn");
        fs::remove_dir_all(dir).ok();
    }

    /// Review finding on c276f912: a pre-step that exits non-zero makes
    /// run_pipeline return Ok with no daemon. A supervised stanza must treat
    /// that as a failed start and retry, not sit down forever.
    #[tokio::test]
    async fn failed_prestep_at_first_start_is_retried() {
        let dir = temp_repo_dir("shell-exec-prestepfail");
        fs::create_dir_all(&dir).expect("create temp dir");
        let flag = dir.join("flag");
        let marker = dir.join("spawns.log");
        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![
                format!(
                    "test -f {f} || {{ touch {f}; exit 1; }}",
                    f = flag.display()
                ),
                format!("echo x >> {}; sleep 30", marker.display()),
            ],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 1,
                max_backoff_secs: 2,
            }),
            health: None,
        });
        exec.healthy_floor_secs = 0;
        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !marker.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let started = marker.exists();
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");
        assert!(started, "daemon never started after a failed pre-step");
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    fn exit_by_code(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[cfg(unix)]
    fn exit_by_signal(sig: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(sig)
    }

    /// Incident backoff1003: a daemon that ran healthy for hours and then got
    /// SIGTERM on a deploy waited the full 60 s cap, because the delay only ever
    /// doubled. A long healthy run must reset the delay to the initial value.
    #[cfg(unix)]
    #[test]
    fn long_healthy_uptime_resets_backoff_to_initial() {
        let plan = plan_restart(60, 5, 60, Duration::from_secs(3600), 10, &exit_by_code(1));
        assert_eq!(plan.wait_secs, 5);
        assert_eq!(plan.next_backoff, 10);
    }

    /// A daemon that dies right after spawn keeps the exponential growth.
    #[cfg(unix)]
    #[test]
    fn quick_crash_keeps_growing_backoff() {
        let plan = plan_restart(20, 5, 60, Duration::from_millis(300), 10, &exit_by_code(1));
        assert_eq!(plan.wait_secs, 20);
        assert_eq!(plan.next_backoff, 40);
    }

    /// A SIGTERM after a healthy run (a deploy), by signal or as shell exit 143,
    /// restarts at the initial delay and does not grow the crash streak.
    #[cfg(unix)]
    #[test]
    fn sigterm_after_healthy_run_is_a_restart_not_a_crash() {
        for status in [exit_by_signal(15), exit_by_code(143)] {
            let plan = plan_restart(40, 5, 60, Duration::from_secs(3600), 10, &status);
            assert_eq!(plan.wait_secs, 5, "{status:?}");
            assert_eq!(plan.next_backoff, 5, "{status:?}");
        }
    }

    /// Codex review: a daemon that keeps exiting 143 right after spawn must not
    /// dodge the backoff and respawn at the initial delay forever.
    #[cfg(unix)]
    #[test]
    fn quick_repeated_sigterm_exit_still_backs_off() {
        for status in [exit_by_signal(15), exit_by_code(143)] {
            let plan = plan_restart(20, 5, 60, Duration::from_millis(300), 10, &status);
            assert_eq!(plan.wait_secs, 20, "{status:?}");
            assert_eq!(plan.next_backoff, 40, "{status:?}");
        }
    }

    /// Codex review: with no cap, a daemon must outlive the current wait, not
    /// just 10 s, before the streak resets.
    #[cfg(unix)]
    #[test]
    fn uncapped_backoff_needs_uptime_beyond_the_current_wait() {
        let crashed_early = plan_restart(300, 5, 0, Duration::from_secs(20), 10, &exit_by_code(1));
        assert_eq!(crashed_early.wait_secs, 300);
        assert_eq!(crashed_early.next_backoff, 600);
        let healthy = plan_restart(300, 5, 0, Duration::from_secs(301), 10, &exit_by_code(1));
        assert_eq!(healthy.wait_secs, 5);
    }

    /// SIGKILL and ordinary non-zero exits are still crashes.
    #[cfg(unix)]
    #[test]
    fn sigkill_and_nonzero_exit_are_still_crashes() {
        for status in [exit_by_signal(9), exit_by_code(1), exit_by_code(137)] {
            let plan = plan_restart(10, 5, 60, Duration::from_secs(1), 10, &status);
            assert_eq!(plan.wait_secs, 10, "{status:?}");
            assert_eq!(plan.next_backoff, 20, "{status:?}");
        }
    }

    /// The healthy-uptime bar is at least 10 s and at least the backoff cap, so
    /// a daemon must outlive its own worst wait before it counts as healthy.
    #[test]
    fn healthy_uptime_bar_scales_with_the_cap() {
        assert_eq!(healthy_uptime(10, 5, 60, 5), Duration::from_secs(60));
        assert_eq!(healthy_uptime(10, 1, 2, 1), Duration::from_secs(10));
        assert_eq!(healthy_uptime(10, 0, 0, 0), Duration::from_secs(10));
        assert_eq!(healthy_uptime(10, 90, 0, 90), Duration::from_secs(90));
        assert_eq!(healthy_uptime(10, 5, 0, 300), Duration::from_secs(300));
    }

    /// Wiring proof for backoff1003: the supervisor loop must feed the real
    /// uptime into plan_restart and restart the uptime clock on each respawn.
    /// Two instant crashes grow the wait to the 4 s cap; a run that outlives the
    /// cap then crashes, and the next respawn must come after the initial 1 s,
    /// not the 4 s cap. The crash after that must back off again (2 s), which
    /// only holds when each respawn restarts the uptime clock. Takes about 11 s.
    #[tokio::test]
    async fn supervisor_resets_backoff_after_healthy_uptime() {
        let dir = temp_repo_dir("shell-exec-backoff-reset");
        fs::create_dir_all(&dir).expect("create temp dir");
        let starts = dir.join("starts.log");
        let script = format!(
            "n=$(wc -l < '{f}' 2>/dev/null | tr -d ' '); n=${{n:-0}}; \
             python3 -c 'import time; print(time.time())' >> '{f}'; \
             if [ \"$n\" -eq 2 ]; then sleep 4.5; fi; exit 1",
            f = starts.display()
        );

        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![script],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 1,
                max_backoff_secs: 4,
            }),
            health: None,
        });
        exec.healthy_floor_secs = 0;

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });

        let read_starts = || -> Vec<f64> {
            fs::read_to_string(&starts)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.trim().parse().ok())
                .collect()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while read_starts().len() < 5 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let t = read_starts();
        assert!(t.len() >= 5, "expected 5 spawns, saw {}", t.len());
        // t[2] is the healthy run (about 4.5 s up). A reset gives about
        // 4.5 + 1 + poll latency; no reset would add the full 4 s wait.
        let gap = t[3] - t[2];
        assert!(
            gap < 7.0,
            "respawn after a healthy run waited too long: {gap:.1}s between spawns"
        );
        // t[3] crashed instantly after the reset, so the streak restarts at 1 s
        // and the wait doubles to 2 s. A stale uptime clock would call it healthy
        // and wait only 1 s.
        let gap_after = t[4] - t[3];
        assert!(
            gap_after >= 1.8,
            "a quick crash after the reset must back off again: {gap_after:.1}s between spawns"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// Back-compat: with NO restart/health, the long-lived command is spawned
    /// exactly once and never respawned (today's behavior, byte-identical).
    #[tokio::test]
    async fn without_restart_daemon_is_spawned_once() {
        let dir = temp_repo_dir("shell-exec-norestart");
        fs::create_dir_all(&dir).expect("create temp dir");
        let marker = dir.join("spawns.log");

        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec![format!("echo x >> {}", marker.display())],
            ..Default::default()
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let spawns = fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            spawns, 1,
            "without restart the daemon must spawn exactly once, saw {spawns}"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// A failing health probe kills and respawns the daemon after the failure
    /// threshold. The daemon stays up (sleep) and appends on each spawn; an
    /// always-failing `command` probe must force at least one respawn.
    #[tokio::test]
    async fn health_probe_failure_kills_and_respawns() {
        let dir = temp_repo_dir("shell-exec-health");
        fs::create_dir_all(&dir).expect("create temp dir");
        let marker = dir.join("spawns.log");

        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![format!("echo x >> {}; sleep 300", marker.display())],
            restart: None,
            health: Some(HealthCheck {
                url: None,
                command: Some("false".to_string()),
                interval_secs: 1,
                timeout_secs: 1,
                failure_threshold: 1,
            }),
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });

        // Initial tick is consumed; ~1s later the first probe fails → respawn.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let spawns = fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .count();
        assert!(
            spawns >= 2,
            "failing health probe should have respawned the daemon, saw {spawns} spawn(s)"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// Read the restart-reason records an `Exec` wrote, one JSON object per line.
    fn read_restart_records(path: &Path) -> Vec<serde_json::Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).expect("restart record is JSON"))
            .collect()
    }

    /// Incident restartwhy1022: the engine restarted the live voice server with
    /// no reason anywhere in the harness log. A health-probe restart must leave
    /// one record naming the rule, every probe result that led to it, load1,
    /// and the daemon's uptime.
    #[tokio::test]
    async fn health_probe_restart_records_rule_probes_and_load() {
        let dir = temp_repo_dir("shell-exec-why-health");
        fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("restarts.jsonl");

        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec!["sleep 300".to_string()],
            restart: None,
            health: Some(HealthCheck {
                url: None,
                command: Some("exit 3".to_string()),
                interval_secs: 1,
                timeout_secs: 1,
                failure_threshold: 2,
            }),
        });
        exec.restart_log = Some(log.clone());

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        tokio::time::sleep(Duration::from_millis(3500)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let records = read_restart_records(&log);
        assert!(!records.is_empty(), "a probe restart must leave a record");
        let r = &records[0];
        assert_eq!(r["event"], "worker.restart");
        assert_eq!(r["rule"], "health_probe");
        assert_eq!(r["worker"], "sleep 300");
        let probes = r["last_probes"].as_array().expect("last_probes array");
        assert_eq!(probes.len(), 2, "one entry per failed probe: {r}");
        assert!(probes.iter().all(|p| p == "exit 3"), "probe results: {r}");
        assert!(r["load1"].is_number(), "load1 recorded: {r}");
        assert!(r["uptime_s"].is_number(), "uptime recorded: {r}");
        assert!(r["ts"].is_string(), "timestamp recorded: {r}");

        fs::remove_dir_all(dir).ok();
    }

    /// A probe that hits its timeout is recorded as a timeout, not as a plain
    /// failure: at load1 56 that is the difference between "voice was hung" and
    /// "curl was starved".
    #[tokio::test]
    async fn health_probe_timeout_is_named_in_the_record() {
        let dir = temp_repo_dir("shell-exec-why-timeout");
        fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("restarts.jsonl");

        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec!["sleep 300".to_string()],
            restart: None,
            health: Some(HealthCheck {
                url: None,
                command: Some("sleep 30".to_string()),
                interval_secs: 1,
                timeout_secs: 1,
                failure_threshold: 1,
            }),
        });
        exec.restart_log = Some(log.clone());

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        tokio::time::sleep(Duration::from_millis(3500)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let records = read_restart_records(&log);
        assert!(!records.is_empty(), "a probe restart must leave a record");
        assert_eq!(records[0]["last_probes"][0], "timeout after 1s");

        fs::remove_dir_all(dir).ok();
    }

    /// A crash restart records the exit status and the rule `exit`.
    #[tokio::test]
    async fn exit_restart_records_rule_and_status() {
        let dir = temp_repo_dir("shell-exec-why-exit");
        fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("restarts.jsonl");

        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec!["exit 7".to_string()],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 0,
                max_backoff_secs: 0,
            }),
            health: None,
        });
        exec.restart_log = Some(log.clone());

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        tokio::time::sleep(Duration::from_millis(900)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let records = read_restart_records(&log);
        assert!(!records.is_empty(), "a crash restart must leave a record");
        let r = &records[0];
        assert_eq!(r["rule"], "exit");
        assert_eq!(r["exit_code"], 7);
        assert!(r["uptime_s"].is_number(), "uptime recorded: {r}");
        assert!(r["load1"].is_number(), "load1 recorded: {r}");

        fs::remove_dir_all(dir).ok();
    }

    /// Non-empty lines in a marker file; a missing file counts as zero.
    fn marker_lines(path: &Path) -> usize {
        fs::read_to_string(path).unwrap_or_default().lines().count()
    }

    /// Time from the daemon's second spawn to the first probe after it. The test
    /// process watches both files, so a slow box can only make the spawn look
    /// later (a smaller gap); the assert floors sit well under the interval.
    async fn gap_from_respawn_to_next_probe(spawns: &Path, probes: &Path) -> Duration {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while marker_lines(spawns) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "daemon never respawned"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let respawned_at = std::time::Instant::now();
        let probes_before = marker_lines(probes);
        while marker_lines(probes) <= probes_before {
            assert!(
                std::time::Instant::now() < deadline,
                "no probe after the respawn"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        respawned_at.elapsed()
    }

    /// Incident probegrace1113 (hexhome-ops m-20261106T171020-c4d5): after a
    /// restart the first probe came about 1 s later and counted, and all 41
    /// health_probe rows in worker-restarts.jsonl to 11-06 have uptime under
    /// 70 s against a 90 s budget (interval 30, threshold 3). The crash backoff
    /// sleeps past a tick, so the overdue tick must not fire at the new daemon.
    #[tokio::test]
    async fn crash_respawn_gets_a_full_interval_before_the_next_probe() {
        let dir = temp_repo_dir("shell-exec-grace-crash");
        fs::create_dir_all(&dir).expect("create temp dir");
        let spawns = dir.join("spawns.log");
        let probes = dir.join("probes.log");

        // Generation 1 exits at once; the 4 s backoff outlasts the tick at 3 s.
        let daemon = format!(
            "echo x >> {m}; if [ $(wc -l < {m}) -le 1 ]; then sleep 0.3; exit 1; else sleep 300; fi",
            m = spawns.display()
        );
        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![daemon],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 4,
                max_backoff_secs: 4,
            }),
            health: Some(HealthCheck {
                url: None,
                command: Some(format!("echo x >> {}", probes.display())),
                interval_secs: 3,
                timeout_secs: 2,
                failure_threshold: 10,
            }),
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let gap = gap_from_respawn_to_next_probe(&spawns, &probes).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        assert!(
            gap >= Duration::from_secs(2),
            "a respawned daemon gets a full 3 s interval before its first probe, got {gap:?}"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// Incident probegrace1113, the probe-kill path: the probe's own run time
    /// used to come out of the next daemon's first interval, because the timer
    /// kept its old schedule across the respawn (rows with uptime 34 s).
    #[tokio::test]
    async fn probe_kill_respawn_gets_a_full_interval_before_the_next_probe() {
        let dir = temp_repo_dir("shell-exec-grace-kill");
        fs::create_dir_all(&dir).expect("create temp dir");
        let spawns = dir.join("spawns.log");
        let probes = dir.join("probes.log");

        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![format!("echo x >> {}; sleep 300", spawns.display())],
            restart: None,
            // Tick at 3 s, the failing probe ends at 5 s, respawn. The old
            // schedule ticks again at 6 s, 1 s into the new daemon's life.
            health: Some(HealthCheck {
                url: None,
                command: Some(format!("echo x >> {}; sleep 2; exit 1", probes.display())),
                interval_secs: 3,
                timeout_secs: 3,
                failure_threshold: 1,
            }),
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let gap = gap_from_respawn_to_next_probe(&spawns, &probes).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        assert!(
            gap >= Duration::from_secs(2),
            "a respawned daemon gets a full 3 s interval before its first probe, got {gap:?}"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// Incident probegrace1113, the spawn retry path: a start that only succeeds
    /// on retry is a new daemon too, so it gets its full interval as well.
    /// Generation 1 exits; the respawn at about 2.4 s fails and sets the timer to
    /// about 5.4 s; the retry at about 4.5 s must move that tick out again.
    #[tokio::test]
    async fn spawn_retry_gets_a_full_interval_before_the_next_probe() {
        let dir = temp_repo_dir("shell-exec-grace-retry");
        fs::create_dir_all(&dir).expect("create temp dir");
        let spawns = dir.join("spawns.log");
        let probes = dir.join("probes.log");

        let daemon = format!(
            "echo x >> {m}; if [ $(wc -l < {m}) -le 1 ]; then sleep 0.3; exit 1; else sleep 300; fi",
            m = spawns.display()
        );
        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![daemon],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 2,
                max_backoff_secs: 2,
            }),
            health: Some(HealthCheck {
                url: None,
                command: Some(format!("echo x >> {}", probes.display())),
                interval_secs: 3,
                timeout_secs: 2,
                failure_threshold: 10,
            }),
        });
        exec.fail_spawns
            .store(1, std::sync::atomic::Ordering::SeqCst);

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        let gap = gap_from_respawn_to_next_probe(&spawns, &probes).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        assert!(
            gap >= Duration::from_secs(2),
            "a daemon started by a spawn retry gets a full 3 s interval before its first probe, got {gap:?}"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// Incident probegrace1113, the file watch path: the change lands just before
    /// the 3 s tick, which must not then probe the restarted pipeline.
    #[tokio::test]
    async fn file_watch_restart_gets_a_full_interval_before_the_next_probe() {
        let root = temp_repo_dir("shell-exec-grace-watch");
        let watch_dir = root.join("watch");
        fs::create_dir_all(&watch_dir).expect("create watch directory");
        let watched_file = watch_dir.join("input.txt");
        fs::write(&watched_file, "initial").expect("seed watched file");
        let spawns = root.join("spawns.log");
        let probes = root.join("probes.log");

        let pattern = format!(
            "{}/**/*.txt",
            root.file_name().expect("temp dir name").to_string_lossy()
        );
        let exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: Some(vec![pattern]),
            exec: vec![format!("echo x >> {}; sleep 300", spawns.display())],
            restart: None,
            health: Some(HealthCheck {
                url: None,
                command: Some(format!("echo x >> {}", probes.display())),
                interval_secs: 3,
                timeout_secs: 2,
                failure_threshold: 10,
            }),
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        tokio::time::sleep(Duration::from_millis(2500)).await;
        fs::write(&watched_file, "changed").expect("update watched file");
        let gap = gap_from_respawn_to_next_probe(&spawns, &probes).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        assert!(
            gap >= Duration::from_secs(2),
            "a pipeline restarted by a file change gets a full 3 s interval before its first probe, got {gap:?}"
        );

        fs::remove_dir_all(root).ok();
    }

    /// A crash restart ends the failure streak: a later probe restart must not
    /// list probe failures from the daemon generation that already died.
    #[tokio::test]
    async fn crash_restart_clears_earlier_probe_failures() {
        let dir = temp_repo_dir("shell-exec-why-stale");
        fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("restarts.jsonl");
        let marker = dir.join("spawns.log");

        // First generation exits after ~1.5s, between probe 1 and probe 2.
        // Later generations stay up so the probe restart can follow.
        let daemon = format!(
            "echo x >> {m}; if [ $(wc -l < {m}) -le 1 ]; then sleep 1.5; exit 1; else sleep 300; fi",
            m = marker.display()
        );
        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec![daemon],
            restart: Some(RestartPolicy {
                on_crash: true,
                backoff_secs: 0,
                max_backoff_secs: 0,
            }),
            health: Some(HealthCheck {
                url: None,
                command: Some("exit 3".to_string()),
                interval_secs: 1,
                timeout_secs: 1,
                failure_threshold: 2,
            }),
        });
        exec.restart_log = Some(log.clone());

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        tokio::time::sleep(Duration::from_millis(5500)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        let records = read_restart_records(&log);
        let probe = records
            .iter()
            .find(|r| r["rule"] == "health_probe")
            .expect("a probe restart follows the crash restart");
        assert_eq!(
            probe["last_probes"].as_array().map(Vec::len),
            Some(2),
            "only the current generation's probes: {probe}"
        );

        fs::remove_dir_all(dir).ok();
    }

    /// A bare relative log filename has an empty parent; it must still be written.
    #[tokio::test]
    async fn relative_restart_log_path_is_written() {
        let name = format!(".tmp-restart-rel-{}.jsonl", uuid::Uuid::new_v4());
        let mut exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec![],
            ..Default::default()
        });
        exec.restart_log = Some(std::path::PathBuf::from(&name));
        exec.record_restart("d", "exit", Duration::from_secs(1), serde_json::json!({}));
        let got = read_restart_records(Path::new(&name));
        fs::remove_file(&name).ok();
        assert_eq!(got.len(), 1);
    }

    /// Healthy probes never restart, so they never write a record.
    #[tokio::test]
    async fn passing_probe_writes_no_restart_record() {
        let dir = temp_repo_dir("shell-exec-why-quiet");
        fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("restarts.jsonl");

        let mut exec = Exec::new(ExecConfig {
            stanza: None,
            env: Default::default(),
            watch: None,
            exec: vec!["sleep 300".to_string()],
            restart: None,
            health: Some(HealthCheck {
                url: None,
                command: Some("true".to_string()),
                interval_secs: 1,
                timeout_secs: 1,
                failure_threshold: 1,
            }),
        });
        exec.restart_log = Some(log.clone());

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });
        tokio::time::sleep(Duration::from_millis(2500)).await;
        exec.shutdown().await;
        let _ = runner.await.expect("join run task");

        assert!(read_restart_records(&log).is_empty());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn should_restart_uses_notify_event_kind_and_watch_patterns() {
        let root = temp_repo_dir("shell-exec-should-restart");
        fs::create_dir_all(root.join("nested")).expect("create temp directory");

        let exec = Exec::new(ExecConfig {
            watch: Some(vec![format!(
                "{}/**/*.txt",
                root.file_name().expect("temp dir name").to_string_lossy()
            )]),
            exec: vec![],
            ..Default::default()
        });

        let matching = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(root.join("nested").join("file.txt"));
        assert!(exec.should_restart(&matching));

        let wrong_extension = Event::new(EventKind::Create(CreateKind::File))
            .add_path(root.join("nested").join("file.rs"));
        assert!(!exec.should_restart(&wrong_extension));

        let wrong_kind =
            Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("nested"));
        assert!(!exec.should_restart(&wrong_kind));

        fs::remove_dir_all(root).expect("remove temp directory");
    }

    #[tokio::test]
    async fn run_returns_after_shutdown_without_watchers() {
        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec![],
            ..Default::default()
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        exec.shutdown().await;

        let result = runner.await.expect("join run task");
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_pipeline_stops_when_shutdown_interrupts_intermediate_step() {
        let output_dir = temp_repo_dir("shell-exec-pipeline");
        fs::create_dir_all(&output_dir).expect("create temp directory");
        let output_file = output_dir.join("should-not-exist.txt");

        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec![
                "sleep 30".to_string(),
                format!("printf done > {}", output_file.display()),
            ],
            ..Default::default()
        });

        let pipeline = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run_pipeline().await }
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        exec.shutdown().await;

        let result = pipeline.await.expect("join pipeline task");
        assert!(result.is_ok());
        assert!(
            !output_file.exists(),
            "shutdown should abort later pipeline steps"
        );

        fs::remove_dir_all(output_dir).expect("remove temp directory");
    }

    #[tokio::test]
    async fn run_pipeline_aborts_after_failed_step() {
        let output_dir = temp_repo_dir("shell-exec-failure");
        fs::create_dir_all(&output_dir).expect("create temp directory");
        let output_file = output_dir.join("should-not-exist.txt");

        let exec = Exec::new(ExecConfig {
            watch: None,
            exec: vec![
                "false".to_string(),
                format!("printf done > {}", output_file.display()),
            ],
            ..Default::default()
        });

        exec.run_pipeline().await.expect("run pipeline");
        assert!(
            !output_file.exists(),
            "pipeline should stop after a failed step"
        );

        fs::remove_dir_all(output_dir).expect("remove temp directory");
    }

    #[tokio::test]
    async fn run_restarts_pipeline_when_watched_file_changes() {
        let root = temp_repo_dir("shell-exec-run");
        let watch_dir = root.join("watch");
        fs::create_dir_all(&watch_dir).expect("create watch directory");
        let watched_file = watch_dir.join("input.txt");
        let output_file = root.join("output.txt");
        fs::write(&watched_file, "initial").expect("seed watched file");

        let pattern = format!(
            "{}/**/*.txt",
            root.file_name().expect("temp dir name").to_string_lossy()
        );
        let exec = Exec::new(ExecConfig {
            watch: Some(vec![pattern]),
            exec: vec![format!("printf x >> {}; sleep 5", output_file.display())],
            ..Default::default()
        });

        let runner = tokio::spawn({
            let exec = exec.clone();
            async move { exec.run().await }
        });

        tokio::time::sleep(Duration::from_millis(400)).await;
        fs::write(&watched_file, "changed").expect("update watched file");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let len = fs::read_to_string(&output_file)
                .unwrap_or_default()
                .chars()
                .count();
            if len >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pipeline did not restart after file change"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        exec.shutdown().await;
        let result = runner.await.expect("join run task");
        assert!(result.is_ok());

        fs::remove_dir_all(root).expect("remove temp directory");
    }

    /// Returns PIDs of all alive processes whose PGID matches the given group id.
    fn get_pids_in_group(pgid: i32) -> Vec<i32> {
        let output = std::process::Command::new("ps")
            .args(["-eo", "pid,pgid"])
            .output()
            .expect("failed to run ps");
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout
            .lines()
            .skip(1) // header
            .filter_map(|line| {
                let mut cols = line.split_whitespace();
                let pid: i32 = cols.next()?.parse().ok()?;
                let group: i32 = cols.next()?.parse().ok()?;
                if group == pgid { Some(pid) } else { None }
            })
            .collect()
    }
}
