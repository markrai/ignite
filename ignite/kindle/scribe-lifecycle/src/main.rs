//! Kindle appmgrd lifecycle host / probe.
//!
//! Protocol (proven from KOReaderIntegration `src/koreader/main.c` and matching
//! SH Integration launcher strings on FW 5.18.6):
//!
//! 1. `LipcOpenEx(<lipcId>)`
//! 2. Register write-only string props: `load`, `go`, `pause`, `unload`
//! 3. `LipcSetStringProperty(com.lab126.appmgrd, runresult, "0:<lipcId>")`
//! 4. On each lifecycle write: parse `"<id>:..."`, reply
//!    `LipcSetStringProperty(com.lab126.appmgrd, "<prop>result", "<id>:0:")`
//! 5. On `unload`: acknowledge, then exit normally
//!
//! Probe mode never opens framebuffer, HWTCON, stylus, or notebook data.

// Must precede every other module: shadows the std print macros crate-wide (U1B.1).
#[macro_use]
mod stdio;

mod launch_health;
mod protocol;

#[cfg(test)]
mod admission_model;

#[cfg(unix)]
mod candidate_health;

#[cfg(unix)]
mod deferred_install;

#[cfg(unix)]
mod lipc;

#[cfg(unix)]
mod launch_gate;

#[cfg(unix)]
mod qualification;

#[cfg(unix)]
mod log_sink;

#[cfg(unix)]
mod runtime_staging;

#[cfg(unix)]
mod updater_lock;

#[cfg(unix)]
mod storage_transition;

#[cfg(all(test, unix))]
mod lock_test_support;

#[cfg(unix)]
mod unix_main {
    use crate::candidate_health::{
        assess_default_promotion, EvidenceObserver, EvidenceReport, InitialEvidence, LaunchAttempt,
        DEFAULT_UPDATE_DIR,
    };
    use crate::launch_gate::{
        block_decisions_after_setup_failure, DecisionBoundary, EvidenceWorkerActivity,
        HostLaunchCoordination,
    };
    use crate::launch_health::{
        clear_handshake_environment, LaunchState, ObserverEvent, PreparedLaunchHealth,
    };
    use crate::lipc::{ChildSupervisor, LIPCcode, LifecycleState, LipcHandle, LipcLib, LIPC_OK};
    use crate::protocol::{
        ack_value, relay_line_for_powerd_event, request_id_from_payload, result_property,
        runresult_value, unrequested_exit_reason, DisplayMonitor, CHILD_DISPLAY_EVENTS_FLAG,
        EVENT_EXITING_SCREENSAVER, EVENT_GOING_TO_SCREENSAVER, KINDLE_HOME_APP_URI, POWERD,
    };
    use crate::storage_transition::{
        run_bounded, wait_or_kill, StopOutcome, StorageAction, StorageEvent, StorageTransition,
        HELPER_BUDGET, KILL_REAP_BUDGET, PROP_DEFER_UNMOUNT, PROP_READY_TO_UNMOUNT,
        STORAGE_SHUTDOWN_BUDGET, VOLUMD,
    };
    use std::ffi::CStr;
    use std::io::Write;
    use std::os::raw::{c_char, c_void};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const APPMGRD: &str = "com.lab126.appmgrd";
    const DEFAULT_LIPC_SO: &str = "/usr/lib/liblipc.so.1";
    const DEFAULT_PROBE_SERVICE: &str = "com.markrai.ignite.lifecycleprobe";
    const DEFAULT_SCRIBE_SERVICE: &str = "com.markrai.ignite";
    const DEFAULT_LOG_PROBE: &str = "/mnt/us/scribe-app/logs/lifecycle-probe.log";
    const DEFAULT_LOG_HOST: &str = "/mnt/us/scribe-app/logs/lifecycle-host.log";
    const DEFAULT_CHILD: &str = "/mnt/us/scribe-app/bin/scribe-app";
    const DEFAULT_CHILD_LOG: &str = "/mnt/us/scribe-app/logs/scribe-app.child.log";
    const CHILD_SHUTDOWN_BUDGET: Duration = Duration::from_secs(45);
    const LAUNCH_HEALTH_TIMEOUT: Duration = Duration::from_secs(120);
    const READY_RUNNING_CHECKPOINT: Duration = Duration::from_secs(60);
    #[cfg(debug_assertions)]
    pub const TEST_PRODUCTION_GO_ARGUMENT: &str = "--test-production-go-dispatch";

    static STATE: OnceLock<LifecycleState> = OnceLock::new();
    static LIB: OnceLock<LipcLib> = OnceLock::new();
    static CHILD_LOG: OnceLock<String> = OnceLock::new();
    static DISPLAY_MONITOR: Mutex<Option<DisplayMonitor>> = Mutex::new(None);
    /// Installed (canonical) executable identities used for candidate-health evidence. When the
    /// host runs from a staged generation, evidence still verifies the installed release.
    static EVIDENCE_IDENTITY: OnceLock<(String, Option<PathBuf>)> = OnceLock::new();
    /// RAM-first log routing for this session (U1B.1a); absent = storage route (pre-U1B.1a).
    static RAM_LOGS: OnceLock<crate::log_sink::RamLogs> = OnceLock::new();
    /// FT.5B.2b: USB drive-mode state for this host process (see `storage_transition`).
    static STORAGE: Mutex<StorageTransition> = Mutex::new(StorageTransition::new());

    /// Internal re-exec handoff from the installed host to its staged generation (U1B.1).
    #[derive(Debug, Clone)]
    struct StagedHandoff {
        generation: PathBuf,
        lease_fd: i32,
        installed_lifecycle: PathBuf,
        installed_child: String,
    }

    #[derive(Debug, Clone)]
    struct Args {
        service: String,
        log_path: String,
        lipc_so: PathBuf,
        child_bin: Option<String>,
        child_args: Vec<String>,
        child_log: String,
        probe: bool,
        experimental_display_monitor: bool,
        /// tmpfs directory for executable staging; `None` runs directly from the installed paths.
        runtime_dir: Option<PathBuf>,
        staged: Option<StagedHandoff>,
        /// Private tmpfs directory for RAM-first logs; `None` keeps logs on storage.
        ram_log_dir: Option<PathBuf>,
    }

    fn usage() -> ! {
        eprintln!(
            "scribe-lifecycle — Kindle appmgrd lifecycle host / probe\n\n\
             Probe (no FB/stylus/data):\n\
               scribe-lifecycle --probe\n\n\
             Read-only pending-release assessment (never authorizes promotion):\n\
               scribe-lifecycle --assess-promotion\n\n\
             Exclusive decision boundary (coordination only; no authorization):\n\
               scribe-lifecycle --check-promotion-decision-boundary\n\n\
             Boundary-aware pending-release assessment (never authorizes promotion):\n\
               scribe-lifecycle --assess-promotion-with-boundary\n\n\
             Production host:\n\
               scribe-lifecycle --host [--service com.markrai.ignite] \\\n\
                 [--log HOST_LOG] [--child-log CHILD_LOG] \\\n\
                 --child /mnt/us/scribe-app/bin/scribe-app -- \\\n\
                 --confirm-write --data-dir /mnt/us/scribe-data\n\n\
             Display-state relay (production host script; required for Books):\n\
               --experimental-display-monitor\n\n\
             Executable residency (host only; default --runtime-dir /dev/shm/ignite-runtime):\n\
               --runtime-dir DIR | --no-runtime-staging\n\
             RAM-first logs (host only; default --ram-log-dir /dev/shm/ignite-logs):\n\
               --ram-log-dir DIR | --no-ram-log\n"
        );
        std::process::exit(2);
    }

    fn parse_args() -> Args {
        let mut rest: Vec<String> = std::env::args().skip(1).collect();
        if rest.iter().any(|a| a == "-h" || a == "--help") {
            usage();
        }

        let mut probe = false;
        let mut host = false;
        let mut experimental_display_monitor = false;
        let mut service: Option<String> = None;
        let mut log_path: Option<String> = None;
        let mut lipc_so = PathBuf::from(DEFAULT_LIPC_SO);
        let mut child_bin: Option<String> = None;
        let mut child_log: Option<String> = None;
        let mut child_args: Vec<String> = Vec::new();
        let mut runtime_dir = Some(PathBuf::from(crate::runtime_staging::DEFAULT_RUNTIME_DIR));
        let mut staged_generation: Option<PathBuf> = None;
        let mut lease_fd: Option<i32> = None;
        let mut installed_lifecycle: Option<PathBuf> = None;
        let mut installed_child: Option<String> = None;
        let mut ram_log_dir = Some(PathBuf::from(crate::log_sink::DEFAULT_RAM_LOG_DIR));
        let mut i = 0;

        while i < rest.len() {
            match rest[i].as_str() {
                "--probe" => {
                    probe = true;
                    i += 1;
                }
                "--host" => {
                    host = true;
                    i += 1;
                }
                "--experimental-display-monitor" => {
                    experimental_display_monitor = true;
                    i += 1;
                }
                "--service" => {
                    service = Some(rest.get(i + 1).cloned().unwrap_or_else(|| usage()));
                    i += 2;
                }
                "--log" => {
                    log_path = Some(rest.get(i + 1).cloned().unwrap_or_else(|| usage()));
                    i += 2;
                }
                "--lipc-so" => {
                    lipc_so = PathBuf::from(rest.get(i + 1).cloned().unwrap_or_else(|| usage()));
                    i += 2;
                }
                "--child-log" => {
                    child_log = Some(rest.get(i + 1).cloned().unwrap_or_else(|| usage()));
                    i += 2;
                }
                "--child" => {
                    child_bin = Some(rest.get(i + 1).cloned().unwrap_or_else(|| usage()));
                    i += 2;
                }
                "--runtime-dir" => {
                    runtime_dir = Some(PathBuf::from(
                        rest.get(i + 1).cloned().unwrap_or_else(|| usage()),
                    ));
                    i += 2;
                }
                "--no-runtime-staging" => {
                    runtime_dir = None;
                    i += 1;
                }
                "--ram-log-dir" => {
                    ram_log_dir = Some(PathBuf::from(
                        rest.get(i + 1).cloned().unwrap_or_else(|| usage()),
                    ));
                    i += 2;
                }
                "--no-ram-log" => {
                    ram_log_dir = None;
                    i += 1;
                }
                "--staged-runtime" => {
                    staged_generation = Some(PathBuf::from(
                        rest.get(i + 1).cloned().unwrap_or_else(|| usage()),
                    ));
                    i += 2;
                }
                "--runtime-lease-fd" => {
                    lease_fd = Some(
                        rest.get(i + 1)
                            .and_then(|v| v.parse::<i32>().ok())
                            .filter(|fd| *fd > 2)
                            .unwrap_or_else(|| usage()),
                    );
                    i += 2;
                }
                "--installed-lifecycle" => {
                    installed_lifecycle = Some(PathBuf::from(
                        rest.get(i + 1).cloned().unwrap_or_else(|| usage()),
                    ));
                    i += 2;
                }
                "--installed-child" => {
                    installed_child = Some(rest.get(i + 1).cloned().unwrap_or_else(|| usage()));
                    i += 2;
                }
                "--" => {
                    child_args.extend(rest.split_off(i + 1));
                    break;
                }
                other => {
                    eprintln!("unknown argument: {other}");
                    usage();
                }
            }
        }

        if !probe && !host {
            eprintln!("error: specify --probe or --host");
            usage();
        }
        if probe && experimental_display_monitor {
            eprintln!("error: experimental display monitoring requires --host");
            usage();
        }
        if probe && host {
            eprintln!("error: --probe and --host are mutually exclusive");
            usage();
        }
        let staged = match (
            staged_generation,
            lease_fd,
            installed_lifecycle,
            installed_child,
        ) {
            (None, None, None, None) => None,
            (
                Some(generation),
                Some(lease_fd),
                Some(installed_lifecycle),
                Some(installed_child),
            ) if host => Some(StagedHandoff {
                generation,
                lease_fd,
                installed_lifecycle,
                installed_child,
            }),
            _ => {
                eprintln!("error: incomplete staged-runtime handoff");
                usage();
            }
        };

        if probe {
            Args {
                service: service.unwrap_or_else(|| DEFAULT_PROBE_SERVICE.to_string()),
                log_path: log_path.unwrap_or_else(|| DEFAULT_LOG_PROBE.to_string()),
                lipc_so,
                child_bin: None,
                child_args: Vec::new(),
                child_log: DEFAULT_CHILD_LOG.to_string(),
                probe: true,
                experimental_display_monitor: false,
                runtime_dir: None,
                staged: None,
                ram_log_dir: None,
            }
        } else {
            Args {
                service: service.unwrap_or_else(|| DEFAULT_SCRIBE_SERVICE.to_string()),
                log_path: log_path.unwrap_or_else(|| DEFAULT_LOG_HOST.to_string()),
                lipc_so,
                child_bin: Some(child_bin.unwrap_or_else(|| DEFAULT_CHILD.to_string())),
                child_args,
                child_log: child_log.unwrap_or_else(|| DEFAULT_CHILD_LOG.to_string()),
                probe: false,
                experimental_display_monitor,
                runtime_dir,
                staged,
                ram_log_dir,
            }
        }
    }

    fn state() -> &'static LifecycleState {
        STATE.get().expect("lifecycle state")
    }

    fn lib() -> &'static LipcLib {
        LIB.get().expect("lipc lib")
    }

    fn cstr<'a>(p: *const c_char) -> &'a str {
        if p.is_null() {
            return "";
        }
        unsafe { CStr::from_ptr(p).to_str().unwrap_or("") }
    }

    fn payload_from_value(value: *mut c_void) -> String {
        if value.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(value as *const c_char) }
            .to_string_lossy()
            .into_owned()
    }

    fn acknowledge(lipc: LipcHandle, property: &str, payload: &str) -> LIPCcode {
        let id = request_id_from_payload(payload);
        let ack = ack_value(id);
        let target = result_property(property);
        state().log(&format!(
            "lifecycle_ack prop={property} payload={payload:?} result_prop={target} value={ack}"
        ));
        if let Err(e) = lib().set_string(lipc, APPMGRD, &target, &ack) {
            state().log(&format!("lifecycle_ack_failed err={e}"));
        }
        LIPC_OK
    }

    fn report_evidence(report: EvidenceReport) {
        if let Some(coordination) = state().launch_coordination.as_ref() {
            coordination.evidence_report(&report);
        }
        match report.result {
            Ok(()) => state().log(&format!(
                "launch_health_evidence attempt={} outcome={} status=published qualification=unqualified",
                report.launch_uuid, report.outcome
            )),
            Err(error) => state().log(&format!(
                "launch_health_evidence attempt={} outcome={} status=unavailable detail={error:?}",
                report.launch_uuid, report.outcome
            )),
        }
    }

    fn start_evidence_worker(
        child_bin: &str,
        attempt: LaunchAttempt,
        started_at: Instant,
        initial: InitialEvidence,
        activity: Option<EvidenceWorkerActivity>,
    ) -> std::io::Result<EvidenceObserver> {
        let update_dir = std::path::PathBuf::from(DEFAULT_UPDATE_DIR);
        let (app, lifecycle) = match EVIDENCE_IDENTITY.get() {
            Some((app, lifecycle)) => (std::path::PathBuf::from(app), lifecycle.clone()),
            None => (std::path::PathBuf::from(child_bin), None),
        };
        if let Some(activity) = activity {
            EvidenceObserver::start_tracked(
                update_dir,
                app,
                lifecycle,
                attempt,
                started_at,
                initial,
                activity,
                report_evidence,
            )
        } else {
            EvidenceObserver::start(
                update_dir,
                app,
                lifecycle,
                attempt,
                started_at,
                initial,
                report_evidence,
            )
        }
    }

    fn log_health_event(
        attempt: &str,
        pid: u32,
        event: ObserverEvent,
        evidence: &mut Option<EvidenceObserver>,
        now: Instant,
    ) {
        match event {
            ObserverEvent::Ready => {
                state().log(&format!(
                    "launch_health attempt={attempt} pid={pid} state=ready"
                ));
                if let Some(evidence) = evidence.as_mut() {
                    evidence.record_ready(now);
                }
            }
            ObserverEvent::IncorrectIdentifier { received } => state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state=started ack=rejected reason=incorrect_identifier received={received}"
            )),
            ObserverEvent::MalformedAcknowledgment => state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state=started ack=rejected reason=malformed"
            )),
            ObserverEvent::TimedOut => {
                state().log(&format!(
                    "launch_health attempt={attempt} pid={pid} state=timeout compatibility=missing_ack_or_legacy_child"
                ));
                if let Some(evidence) = evidence.as_mut() {
                    evidence.record_timeout(now);
                }
            }
            ObserverEvent::Interrupted { error } => {
                state().log(&format!(
                    "launch_health attempt={attempt} pid={pid} state=interrupted reason=ipc_read_error detail={error:?}"
                ));
                if let Some(evidence) = evidence.as_mut() {
                    evidence.record_interrupted(now);
                }
            }
        }
    }

    fn log_health_child_exit(attempt: &str, pid: u32, before: LaunchState, after: LaunchState) {
        if after == LaunchState::PrematureExit {
            state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state=premature_exit"
            ));
        } else if after == LaunchState::NormalExit {
            state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state=normal_exit_before_ready classification=non_failure"
            ));
        } else {
            state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state={} event=child_exit observation=complete",
                before.as_str()
            ));
        }
    }

    fn signal_term(pid: u32) -> std::io::Result<()> {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn stop_child_sigterm(reason: &str) -> bool {
        let mut guard = match state().child.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(sup) = guard.as_mut() else {
            state().log(&format!("child_stop skipped reason={reason} no_supervisor"));
            return true;
        };
        let Some(pid) = sup.child.as_ref().map(std::process::Child::id) else {
            state().log(&format!("child_stop skipped reason={reason} no_child"));
            return true;
        };
        if let Some(health) = sup.health.as_mut() {
            let before = health.state();
            let attempt = health.attempt().to_owned();
            let after = health.intentional_stop();
            state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state=intentional_stop reason={reason} readiness_before={}",
                before.as_str()
            ));
            debug_assert!(matches!(
                after,
                LaunchState::IntentionalStop
                    | LaunchState::Ready
                    | LaunchState::TimedOut
                    | LaunchState::Interrupted
            ));
        }
        // Close the relay pipe first; the child's reader thread sees EOF.
        sup.events = None;
        state().log(&format!(
            "child_stop reason={reason} pid={pid} signal=SIGTERM budget_s={}",
            CHILD_SHUTDOWN_BUDGET.as_secs()
        ));
        if let Err(e) = signal_term(pid) {
            state().log(&format!("child_sigterm_failed pid={pid} err={e}"));
        }
        let child = sup.child.as_mut().expect("child checked above");
        let deadline = Instant::now() + CHILD_SHUTDOWN_BUDGET;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let successful = status.success();
                    let outcome = if successful {
                        "intentional_stop"
                    } else {
                        "intentional_stop_failed"
                    };
                    state().log(&format!(
                        "child_exited pid={pid} status={status} reason={reason} requested_stop_outcome={outcome}"
                    ));
                    if let Some(evidence) = sup.evidence.as_mut() {
                        evidence.record_intentional_stop(successful, Instant::now());
                    }
                    sup.child = None;
                    sup.health = None;
                    sup.evidence = None;
                    sup.running_activity = None;
                    return true;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        state().log(&format!(
                            "child_shutdown_timeout pid={pid} budget_s={} FAIL",
                            CHILD_SHUTDOWN_BUDGET.as_secs()
                        ));
                        if let Some(evidence) = sup.evidence.as_mut() {
                            evidence.record_interrupted(Instant::now());
                        }
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    state().log(&format!("child_wait_failed pid={pid} err={e}"));
                    if let Some(evidence) = sup.evidence.as_mut() {
                        evidence.record_interrupted(Instant::now());
                    }
                    return false;
                }
            }
        }
    }

    fn start_child_if_configured(payload: &str) -> bool {
        let coordination = state().launch_coordination.clone();
        if coordination.is_none()
            && state().launch_coordination_failed
            && state().degraded_decision_blocker.is_none()
        {
            state().log("go_refused reason=launch_coordination_unavailable");
            return false;
        }
        // Shared admission is atomic with respect to the future exclusive decision gate. It is a
        // nonblocking kernel operation; a held decision refuses this launch before child spawn.
        let _admission = if let Some(coordination) = coordination.as_ref() {
            match coordination.admit_launch() {
                Ok(admission) => Some(admission),
                Err(error) => {
                    state().log(&format!(
                        "go_refused reason=promotion_decision_boundary detail={error}"
                    ));
                    return false;
                }
            }
        } else {
            None
        };
        let mut guard = match state().child.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(sup) = guard.as_mut() else {
            state().log(&format!("go_probe_only payload={payload:?}"));
            return true;
        };
        if let Some(existing) = sup.child.as_mut() {
            let existing_pid = existing.id();
            match existing.try_wait() {
                Ok(Some(status)) => {
                    if let Some(health) = sup.health.as_mut() {
                        let before = health.state();
                        let attempt = health.attempt().to_owned();
                        let after = health.child_exited(status.success());
                        log_health_child_exit(&attempt, existing_pid, before, after);
                    }
                    if let Some(evidence) = sup.evidence.as_mut() {
                        evidence.record_exit(status.success(), Instant::now());
                    }
                    state().log(&format!(
                        "previous_child_exited status={status}; clearing before relaunch"
                    ));
                    sup.child = None;
                    sup.events = None;
                    sup.health = None;
                    sup.evidence = None;
                    sup.running_activity = None;
                }
                Ok(None) => {
                    state().log(&format!(
                        "go_skipped_already_running pid={} payload={payload:?}",
                        existing.id()
                    ));
                    return true;
                }
                Err(e) => {
                    if let Some(health) = sup.health.as_mut() {
                        let attempt = health.attempt().to_owned();
                        let after = health.interrupted();
                        state().log(&format!(
                            "launch_health attempt={attempt} pid={existing_pid} state={} reason=child_poll_failed",
                            after.as_str()
                        ));
                    }
                    if let Some(evidence) = sup.evidence.as_mut() {
                        evidence.record_interrupted(Instant::now());
                    }
                    state().log(&format!("go_child_poll_failed err={e}"));
                    return true;
                }
            }
        }
        if sup.child.is_none() {
            if let Some(health) = sup.health.as_mut() {
                let attempt = health.attempt().to_owned();
                let after = health.interrupted();
                state().log(&format!(
                    "launch_health attempt={attempt} state={} reason=orphaned_observation",
                    after.as_str()
                ));
            }
            sup.health = None;
            if let Some(evidence) = sup.evidence.as_mut() {
                evidence.record_interrupted(Instant::now());
            }
            sup.evidence = None;
            sup.running_activity = None;
            sup.events = None;
        }
        // FT.5B.3: never start the app while USB drive mode is announced or the installed
        // release cannot be reached (storage exported). The launch is refused, not attempted.
        if let Some(reason) = storage_launch_refusal(&sup.child_bin) {
            state().log(&format!("go_refused reason={reason}"));
            return false;
        }
        state().log(&format!(
            "child_start bin={} args={:?} payload={payload:?}",
            sup.child_bin, sup.child_args
        ));
        // appmgrd often attaches the host to /dev/null; keep a dedicated child log.
        let child_log_path = CHILD_LOG.get().map_or(DEFAULT_CHILD_LOG, String::as_str);
        if let Some(parent) = std::path::Path::new(child_log_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let child_log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(child_log_path);
        let (stdout, stderr) = match child_log {
            Ok(f) => {
                let f2 = f.try_clone().ok();
                (
                    f2.map(Stdio::from).unwrap_or_else(Stdio::null),
                    Stdio::from(f),
                )
            }
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let (mut pending_health, launch_attempt) = match PreparedLaunchHealth::new() {
            Ok(health) => {
                let attempt = health.attempt().to_owned();
                (Some(health), attempt)
            }
            Err(e) => {
                state().log(&format!(
                    "launch_health attempt={} state=interrupted reason=ipc_setup_failed detail={:?}",
                    e.attempt, e.error
                ));
                (None, e.attempt)
            }
        };
        let mut command = Command::new(&sup.child_bin);
        clear_handshake_environment(&mut command);
        command.env_remove(crate::log_sink::STDIO_BUDGET_ENV);
        if RAM_LOGS.get().is_some() {
            command.env(
                crate::log_sink::STDIO_BUDGET_ENV,
                crate::log_sink::CHILD_LOG_BUDGET.to_string(),
            );
        }
        command
            .args(&sup.child_args)
            .arg(CHILD_DISPLAY_EVENTS_FLAG)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(stderr);
        if let Some(health) = pending_health.as_ref() {
            health.configure_command(&mut command);
        }
        // Capture ordering without filesystem access. The worker uses this pre-spawn token to keep
        // a delayed older worker from displacing a newer cross-process owner.
        let evidence_attempt = LaunchAttempt::capture(&launch_attempt).ok();
        let mut running_activity = if let Some(coordination) = coordination.as_ref() {
            coordination.begin_launch(&launch_attempt);
            match coordination.running_child_activity() {
                Ok(activity) => Some(activity),
                Err(error) => {
                    coordination.mark_worker_unavailable(&launch_attempt);
                    state().log(&format!(
                        "child_start_refused reason=running_child_coordination detail={error}"
                    ));
                    return false;
                }
            }
        } else {
            None
        };
        let mut worker_activity = if evidence_attempt.is_some() {
            coordination.as_ref().and_then(|coordination| {
                match coordination.evidence_worker_activity() {
                    Ok(activity) => Some(activity),
                    Err(error) => {
                        coordination.mark_worker_unavailable(&launch_attempt);
                        state().log(&format!(
                            "launch_health attempt={launch_attempt} state=interrupted reason=worker_coordination_failed detail={error}"
                        ));
                        None
                    }
                }
            })
        } else {
            if let Some(coordination) = coordination.as_ref() {
                coordination.mark_worker_unavailable(&launch_attempt);
            }
            None
        };
        if let Some(activity) = running_activity.as_ref() {
            activity.configure_command(&mut command);
        }
        match command.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                let started_at = Instant::now();
                state().log(&format!(
                    "child_started pid={} child_log={child_log_path}",
                    pid
                ));
                let observer = pending_health
                    .take()
                    .map(|health| health.spawned(started_at, LAUNCH_HEALTH_TIMEOUT));
                if let Some(health) = observer.as_ref() {
                    state().log(&format!(
                        "launch_health attempt={} pid={pid} state=started timeout_s={} protocol=unix_datagram_v1",
                        health.attempt(),
                        LAUNCH_HEALTH_TIMEOUT.as_secs()
                    ));
                }
                // All evidence filesystem work occurs on a detached worker. This handoff performs
                // only allocation and thread creation on the launch path.
                let evidence = evidence_attempt.and_then(|attempt| {
                    match start_evidence_worker(
                        &sup.child_bin,
                        attempt,
                        started_at,
                        if observer.is_some() {
                            InitialEvidence::Spawned
                        } else {
                            InitialEvidence::Unavailable
                        },
                        worker_activity.take(),
                    ) {
                        Ok(observer) => Some(observer),
                        Err(error) => {
                            if let Some(coordination) = coordination.as_ref() {
                                coordination.mark_worker_unavailable(&launch_attempt);
                            }
                            state().log(&format!(
                                "launch_health attempt={launch_attempt} state=interrupted reason=worker_spawn_failed detail={error}"
                            ));
                            None
                        }
                    }
                });
                sup.events = child.stdin.take();
                if let Some(monitor) = *DISPLAY_MONITOR.lock().unwrap_or_else(|p| p.into_inner()) {
                    if let Some(pipe) = sup.events.as_mut() {
                        let line = monitor.snapshot_line();
                        if let Err(e) = writeln!(pipe, "{line}").and_then(|()| pipe.flush()) {
                            state().log(&format!("display_monitor_snapshot_failed err={e}"));
                            sup.events = None;
                        }
                    }
                }
                sup.child = Some(child);
                sup.health = observer;
                sup.evidence = evidence;
                sup.running_activity = running_activity.take();
                std::thread::spawn(move || watch_child(pid));
            }
            Err(e) => {
                if let Some(health) = pending_health.take() {
                    let observation = health.spawn_failed();
                    state().log(&format!(
                        "launch_health attempt={} state={} reason=child_spawn_failed",
                        observation.attempt(),
                        observation.state().as_str()
                    ));
                }
                if let Some(attempt) = evidence_attempt {
                    if let Err(error) = start_evidence_worker(
                        &sup.child_bin,
                        attempt,
                        Instant::now(),
                        InitialEvidence::SpawnFailed,
                        worker_activity.take(),
                    ) {
                        if let Some(coordination) = coordination.as_ref() {
                            coordination.mark_worker_unavailable(&launch_attempt);
                        }
                        state().log(&format!(
                            "launch_health attempt={launch_attempt} state=interrupted reason=worker_spawn_failed detail={error}"
                        ));
                    }
                }
                state().log(&format!("child_start_failed err={e}"));
            }
        }
        true
    }

    /// Watch one child. Deliberate stops (pause/unload) reap it inside `stop_child_sigterm`
    /// while holding the supervisor lock, so this only ever sees an UNREQUESTED exit.
    ///
    /// Every unrequested exit hands the panel back to Kindle Home (see
    /// [`unrequested_exit_reason`]): a singleton loser included, since this host would otherwise
    /// stay in front with nothing to draw.
    fn watch_child(pid: u32) {
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let status = {
                let Ok(mut guard) = state().child.lock() else {
                    return;
                };
                let Some(sup) = guard.as_mut() else {
                    return;
                };
                if sup.child.as_ref().map(std::process::Child::id) != Some(pid) {
                    return; // stopped deliberately (or replaced)
                }
                let now = Instant::now();
                if let Some(health) = sup.health.as_mut() {
                    let attempt = health.attempt().to_owned();
                    let events = health.poll(now);
                    for event in events {
                        log_health_event(&attempt, pid, event, &mut sup.evidence, now);
                    }
                }
                let wait = sup.child.as_mut().expect("child checked above").try_wait();
                match wait {
                    Ok(None) => {
                        if let Some(evidence) = sup.evidence.as_mut() {
                            evidence.maybe_record_running(now, READY_RUNNING_CHECKPOINT);
                        }
                        None
                    }
                    Ok(Some(status)) => {
                        if let Some(health) = sup.health.as_mut() {
                            let before = health.state();
                            let attempt = health.attempt().to_owned();
                            let after = health.child_exited(status.success());
                            log_health_child_exit(&attempt, pid, before, after);
                        }
                        if let Some(evidence) = sup.evidence.as_mut() {
                            evidence.record_exit(status.success(), now);
                        }
                        sup.child = None;
                        sup.events = None;
                        sup.health = None;
                        sup.evidence = None;
                        sup.running_activity = None;
                        Some(status)
                    }
                    Err(e) => {
                        if let Some(health) = sup.health.as_mut() {
                            let attempt = health.attempt().to_owned();
                            let after = health.interrupted();
                            state().log(&format!(
                                "launch_health attempt={attempt} pid={pid} state={} reason=child_wait_failed",
                                after.as_str()
                            ));
                        }
                        if let Some(evidence) = sup.evidence.as_mut() {
                            evidence.record_interrupted(now);
                        }
                        state().log(&format!("child_watch_failed pid={pid} err={e}"));
                        return;
                    }
                }
            };
            let Some(status) = status else {
                continue;
            };
            state().log(&format!(
                "child_exited_unexpectedly pid={pid} status={status} reason={} action=handoff_kindle_home",
                unrequested_exit_reason(status.code())
            ));
            handoff_to_kindle_home();
            return;
        }
    }

    fn handoff_to_kindle_home() {
        match Command::new("lipc-set-prop")
            .args([APPMGRD, "start", KINDLE_HOME_APP_URI])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(st) => state().log(&format!(
                "handoff_requested target={KINDLE_HOME_APP_URI} status={st}"
            )),
            Err(e) => state().log(&format!("handoff_failed err={e}")),
        }
    }

    /// FT.5B.2b: a volumd storage notice. Advisory and possibly late, duplicated or missing:
    /// crash safety comes from runtime staging, not from this callback. Only bookkeeping happens
    /// on the LIPC thread; the leave itself runs on its own thread so `unload` stays responsive.
    unsafe extern "C" fn on_volumd_event(
        _lipc: LipcHandle,
        name: *const c_char,
        event: *mut c_void,
        _data: *mut c_void,
    ) -> LIPCcode {
        let name = cstr(name).to_string();
        let param = lib().event_int_param(event);
        let Some(parsed) = StorageEvent::parse(&name, param) else {
            return LIPC_OK;
        };
        let (action, label) = {
            let mut storage = STORAGE.lock().unwrap_or_else(|p| p.into_inner());
            let action = storage.observe(parsed);
            (action, storage.label())
        };
        state().log(&format!(
            "storage_event name={name} param={} state={label}",
            param.map_or_else(|| "none".to_owned(), |value| value.to_string())
        ));
        if let StorageAction::Leave { defer } = action {
            if let Err(error) = std::thread::Builder::new()
                .name("storage-leave".into())
                .spawn(move || run_storage_leave(defer))
            {
                state().log(&format!("storage_leave_spawn_failed err={error}"));
            }
        }
        LIPC_OK
    }

    /// Why a launch must not start the app now, if it must not (FT.5B.3). Two independent signals:
    /// the volumd notices seen by this host, and whether the installed app (on the userstore)
    /// is reachable at all, which also covers notices that were missed or came before this host
    /// subscribed. A staged host runs the app from RAM, so it probes the installed path.
    fn storage_launch_refusal(child_bin: &str) -> Option<String> {
        let storage = STORAGE.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if !storage.permits_launch() {
            return Some(format!("storage_transition state={}", storage.label()));
        }
        let installed = EVIDENCE_IDENTITY
            .get()
            .map_or(child_bin, |(installed_child, _)| installed_child.as_str());
        match std::fs::metadata(installed) {
            Ok(metadata) if metadata.is_file() => None,
            Ok(_) => Some(format!(
                "storage_unavailable path={installed} detail=not_a_file"
            )),
            Err(error) => Some(format!(
                "storage_unavailable path={installed} detail={}",
                error.kind()
            )),
        }
    }

    /// Post-shutdown work re-checks the storage state before each irreversible step (FT.5B.3).
    /// A USB connection while it runs stops it at the next step; what is on storage (the
    /// pending-health record, the install intent) is left for the next ordinary session.
    fn storage_permits_post_shutdown_step(step: &str) -> bool {
        let storage = STORAGE.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if storage.permits_post_shutdown_work() {
            return true;
        }
        state().log(&format!(
            "post_shutdown_stopped step={step} reason=storage_transition state={}",
            storage.label()
        ));
        false
    }

    fn set_volumd_property(property: &str) -> bool {
        match run_bounded(
            Command::new("lipc-set-prop").args(["-i", VOLUMD, property, "1"]),
            HELPER_BUDGET,
        ) {
            Ok(ok) => {
                state().log(&format!("storage_volumd_set prop={property} ok={ok}"));
                ok
            }
            Err(error) => {
                state().log(&format!("storage_volumd_set prop={property} err={error}"));
                false
            }
        }
    }

    /// One bounded graceful leave: optional deferral, SIGTERM with a short budget (then SIGKILL),
    /// release, and the established handoff to Kindle Home so appmgrd unloads Ignite.
    fn run_storage_leave(defer: bool) {
        state().log(&format!("storage_leave begin defer={defer}"));
        let deferred = defer && set_volumd_property(PROP_DEFER_UNMOUNT);
        let stopped = stop_child_for_storage();
        if deferred {
            set_volumd_property(PROP_READY_TO_UNMOUNT);
        }
        // Only a foreground session hands the panel back; a paused Ignite has no child, and
        // forcing Home then would disturb whatever the user is doing.
        if stopped && !state().done.load(Ordering::SeqCst) {
            handoff_to_kindle_home();
        }
        state().log(&format!("storage_leave done child_stopped={stopped}"));
    }

    /// SIGTERM the child (its ordinary shutdown: input stops, pending notebook and reader state
    /// is saved through the existing contracts) and wait at most [`STORAGE_SHUTDOWN_BUDGET`],
    /// then SIGKILL. Returns whether a child was running. The session is recorded as
    /// interrupted, never as an ordinary stop, so it can never qualify an install.
    fn stop_child_for_storage() -> bool {
        let mut guard = match state().child.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(sup) = guard.as_mut() else {
            return false;
        };
        let Some(pid) = sup.child.as_ref().map(std::process::Child::id) else {
            state().log("storage_child_stop skipped reason=no_child");
            return false;
        };
        if let Some(health) = sup.health.as_mut() {
            let attempt = health.attempt().to_owned();
            let after = health.interrupted();
            state().log(&format!(
                "launch_health attempt={attempt} pid={pid} state={} reason=storage_transition",
                after.as_str()
            ));
        }
        sup.events = None;
        state().log(&format!(
            "child_stop reason=storage pid={pid} signal=SIGTERM budget_ms={}",
            STORAGE_SHUTDOWN_BUDGET.as_millis()
        ));
        if let Err(e) = signal_term(pid) {
            state().log(&format!("child_sigterm_failed pid={pid} err={e}"));
        }
        let child = sup.child.as_mut().expect("child checked above");
        let outcome = wait_or_kill(
            child,
            STORAGE_SHUTDOWN_BUDGET,
            KILL_REAP_BUDGET,
            Duration::from_millis(20),
        );
        state().log(&format!(
            "child_exited pid={pid} reason=storage outcome={outcome:?}"
        ));
        if let Some(evidence) = sup.evidence.as_mut() {
            evidence.record_interrupted(Instant::now());
        }
        // Even an unreaped child is abandoned: nothing may wait on storage that is gone.
        if matches!(outcome, StopOutcome::Unreaped { .. }) {
            state().log(&format!("storage_child_unreaped pid={pid} action=abandon"));
        }
        sup.child = None;
        sup.health = None;
        sup.evidence = None;
        sup.running_activity = None;
        true
    }

    unsafe extern "C" fn on_load(
        lipc: LipcHandle,
        property: *const c_char,
        value: *mut c_void,
        _data: *mut c_void,
    ) -> LIPCcode {
        let prop = cstr(property);
        let payload = payload_from_value(value);
        state().load_seen.store(true, Ordering::SeqCst);
        state().log(&format!("lifecycle_event prop={prop} payload={payload:?}"));
        acknowledge(lipc, prop, &payload)
    }

    unsafe extern "C" fn on_go(
        lipc: LipcHandle,
        property: *const c_char,
        value: *mut c_void,
        _data: *mut c_void,
    ) -> LIPCcode {
        let prop = cstr(property);
        let payload = payload_from_value(value);
        state().go_seen.store(true, Ordering::SeqCst);
        state().log(&format!("lifecycle_event prop={prop} payload={payload:?}"));
        dispatch_go(&payload, || acknowledge(lipc, prop, &payload))
    }

    /// Shared by the production LIPC callback and the Linux subprocess fixture. The fixture thus
    /// exercises the same launch-admission and acknowledgment decision used by appmgrd.
    fn dispatch_go<F>(payload: &str, acknowledge_launch: F) -> LIPCcode
    where
        F: FnOnce() -> LIPCcode,
    {
        if start_child_if_configured(payload) {
            acknowledge_launch()
        } else {
            // A successful goresult would falsely tell appmgrd that a child was admitted. Returning
            // a nonzero callback result leaves the request failed while the decision gate is held.
            state().log("lifecycle_ack_skipped prop=go reason=launch_not_admitted");
            1
        }
    }

    /// Debug-only Linux integration fixture for the production `go` dispatch. It does not load
    /// LIPC, but it uses the production callback body, lifecycle state, supervisor, and spawn path.
    #[cfg(debug_assertions)]
    pub fn run_test_production_go_dispatch() -> ! {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        if args.len() != 7 || args[0] != std::ffi::OsStr::new(TEST_PRODUCTION_GO_ARGUMENT) {
            eprintln!(
                "usage: scribe-lifecycle {TEST_PRODUCTION_GO_ARGUMENT} HOST_READY TRIGGER CHILD_MARKER ACK_MARKER RESULT LOG"
            );
            std::process::exit(2);
        }
        let host_ready = PathBuf::from(&args[1]);
        let trigger = PathBuf::from(&args[2]);
        let child_marker = PathBuf::from(&args[3]);
        let ack_marker = PathBuf::from(&args[4]);
        let result_path = PathBuf::from(&args[5]);
        let log_path = PathBuf::from(&args[6]);

        let coordination = match HostLaunchCoordination::start() {
            Ok(coordination) => Arc::new(coordination),
            Err(error) => {
                eprintln!("production_go_fixture_coordination_failed: {error}");
                std::process::exit(error.exit_code());
            }
        };
        let completed_launch = "00112233445566778899aabbccddeeff";
        coordination.begin_launch(completed_launch);
        coordination.evidence_report(&EvidenceReport {
            launch_uuid: completed_launch.to_owned(),
            outcome: "fixture_complete",
            result: Ok(()),
            terminal: true,
        });

        let child = ChildSupervisor {
            child_bin: "/bin/sh".to_owned(),
            child_args: vec![
                "-c".to_owned(),
                "printf 'spawned\\n' > \"$1\"".to_owned(),
                "sh".to_owned(),
                child_marker.to_string_lossy().into_owned(),
            ],
            child: None,
            events: None,
            health: None,
            evidence: None,
            running_activity: None,
        };
        let _ = CHILD_LOG.set(log_path.to_string_lossy().into_owned());
        let _ = STATE.set(LifecycleState {
            service_name: "test.production.go".to_owned(),
            log_path: log_path.to_string_lossy().into_owned(),
            done: AtomicBool::new(false),
            unload_seen: AtomicBool::new(false),
            pause_seen: AtomicBool::new(false),
            go_seen: AtomicBool::new(false),
            load_seen: AtomicBool::new(false),
            child_shutdown_confirmed: AtomicBool::new(false),
            launch_coordination: Some(coordination),
            degraded_decision_blocker: None,
            launch_coordination_failed: false,
            child: Mutex::new(Some(child)),
        });
        if let Err(error) = std::fs::write(&host_ready, b"ready\n") {
            eprintln!("production_go_fixture_ready_failed: {error}");
            std::process::exit(1);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while !trigger.exists() {
            if Instant::now() >= deadline {
                eprintln!("production_go_fixture_trigger_timed_out");
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = dispatch_go("fixture:", || {
            if std::fs::write(&ack_marker, b"acknowledged\n").is_ok() {
                LIPC_OK
            } else {
                1
            }
        });
        if let Err(error) = std::fs::write(&result_path, format!("{result}\n")) {
            eprintln!("production_go_fixture_result_failed: {error}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    unsafe extern "C" fn on_pause(
        lipc: LipcHandle,
        property: *const c_char,
        value: *mut c_void,
        _data: *mut c_void,
    ) -> LIPCcode {
        let prop = cstr(property);
        let payload = payload_from_value(value);
        state().pause_seen.store(true, Ordering::SeqCst);
        state().log(&format!("lifecycle_event prop={prop} payload={payload:?}"));
        let _ = stop_child_sigterm("pause");
        acknowledge(lipc, prop, &payload)
    }

    unsafe extern "C" fn on_unload(
        lipc: LipcHandle,
        property: *const c_char,
        value: *mut c_void,
        _data: *mut c_void,
    ) -> LIPCcode {
        let prop = cstr(property);
        let payload = payload_from_value(value);
        state().unload_seen.store(true, Ordering::SeqCst);
        state().log(&format!("lifecycle_event prop={prop} payload={payload:?}"));
        let ok = stop_child_sigterm("unload");
        let code = acknowledge(lipc, prop, &payload);
        if !ok {
            state().log("unload_child_shutdown_budget_exceeded FAIL");
            state()
                .child_shutdown_confirmed
                .store(false, Ordering::SeqCst);
        } else {
            state()
                .child_shutdown_confirmed
                .store(true, Ordering::SeqCst);
        }
        state().done.store(true, Ordering::SeqCst);
        state().log("lifecycle_done unload_ack_sent exiting");
        code
    }

    /// F11.1: relay a powerd screensaver event to the child. Never touches `/dev/fb0`; the
    /// child remains the only Scribe renderer.
    fn relay_display_event(event: &str) {
        let Some(line) = relay_line_for_powerd_event(event) else {
            return;
        };
        let mut guard = match state().child.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if let Some(monitor) = DISPLAY_MONITOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            monitor.observe(event);
        }
        let Some(sup) = guard.as_mut() else {
            return;
        };
        let Some(pipe) = sup.events.as_mut() else {
            state().log(&format!(
                "display_relay_skipped event={event} no_child_pipe"
            ));
            return;
        };
        match pipe
            .write_all(
                format!(
                    "{line}
"
                )
                .as_bytes(),
            )
            .and_then(|()| pipe.flush())
        {
            Ok(()) => state().log(&format!("display_relay event={event} line={line}")),
            Err(e) => {
                state().log(&format!("display_relay_failed event={event} err={e}"));
                sup.events = None;
            }
        }
    }

    unsafe extern "C" fn on_powerd_event(
        _lipc: LipcHandle,
        name: *const c_char,
        _event: *mut c_void,
        _data: *mut c_void,
    ) -> LIPCcode {
        let event = cstr(name).to_string();
        state().log(&format!("powerd_event name={event}"));
        relay_display_event(&event);
        LIPC_OK
    }

    fn ensure_log_parent(path: &str) {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    pub fn run() {
        let process_args: Vec<String> = std::env::args().skip(1).collect();
        if process_args
            .iter()
            .any(|argument| argument == "--assess-promotion")
        {
            if process_args != ["--assess-promotion"] {
                eprintln!("error: --assess-promotion does not accept other arguments");
                usage();
            }
            let report = assess_default_promotion();
            print!("{report}");
            std::process::exit(report.exit_code());
        }

        let args = parse_args();
        ensure_log_parent(&args.log_path);
        let runtime = stage_runtime_or_continue(&args);

        let (launch_coordination, degraded_decision_blocker, coordination_error) = if args.probe {
            (None, None, None)
        } else {
            match HostLaunchCoordination::start() {
                Ok(coordination) => (Some(Arc::new(coordination)), None, None),
                Err(error) => {
                    let blocker = block_decisions_after_setup_failure();
                    let detail = match &blocker {
                        Ok(_) => error.to_string(),
                        Err(blocker_error) => {
                            format!("{error}; degraded blocker failed: {blocker_error}")
                        }
                    };
                    (None, blocker.ok(), Some(detail))
                }
            }
        };

        // U1B.1a: RAM-first logs, only for a host that owns the host lock (single live session).
        let mut log_notes: Vec<String> = Vec::new();
        let mut log_path = args.log_path.clone();
        let mut child_log = args.child_log.clone();
        match (&args.ram_log_dir, launch_coordination.is_some()) {
            (Some(dir), true) => match crate::log_sink::RamLogs::prepare(
                dir,
                std::path::Path::new(&args.log_path),
                std::path::Path::new(&args.child_log),
            ) {
                Ok(logs) => {
                    // Startup is not shutdown-critical: persist what a previous session left.
                    log_notes.extend(
                        logs.flush()
                            .into_iter()
                            .map(|r| format!("{r} phase=startup")),
                    );
                    log_path = logs.host.ram.to_string_lossy().into_owned();
                    child_log = logs.child.ram.to_string_lossy().into_owned();
                    crate::log_sink::set_host_budget(crate::log_sink::HOST_LOG_BUDGET);
                    log_notes.push(format!(
                        "log_sink route=ram dir={} host_budget={} child_budget={} persist_host={} persist_child={}",
                        dir.display(),
                        crate::log_sink::HOST_LOG_BUDGET,
                        crate::log_sink::CHILD_LOG_BUDGET,
                        args.log_path,
                        args.child_log
                    ));
                    let _ = RAM_LOGS.set(logs);
                }
                Err(e) => log_notes.push(format!(
                    "log_sink route=storage reason=ram_dir_unusable detail={e}"
                )),
            },
            (Some(_), false) => {
                log_notes.push("log_sink route=storage reason=no_host_lock".to_owned())
            }
            (None, _) => {
                if !args.probe {
                    log_notes.push("log_sink route=storage reason=disabled".to_owned());
                }
            }
        }
        let _ = CHILD_LOG.set(child_log);

        let child = args.child_bin.as_ref().map(|bin| ChildSupervisor {
            child_bin: bin.clone(),
            child_args: args.child_args.clone(),
            child: None,
            events: None,
            health: None,
            evidence: None,
            running_activity: None,
        });

        let st = LifecycleState {
            service_name: args.service.clone(),
            log_path,
            done: AtomicBool::new(false),
            unload_seen: AtomicBool::new(false),
            pause_seen: AtomicBool::new(false),
            go_seen: AtomicBool::new(false),
            load_seen: AtomicBool::new(false),
            child_shutdown_confirmed: AtomicBool::new(false),
            launch_coordination,
            launch_coordination_failed: coordination_error.is_some(),
            degraded_decision_blocker,
            child: Mutex::new(child),
        };
        let _ = STATE.set(st);
        for note in log_notes {
            state().log(&note);
        }

        if let Some(error) = coordination_error {
            state().log(&format!(
                "launch_coordination status=unavailable decisions=refused detail={error}"
            ));
        } else if state().launch_coordination.is_some() {
            state().log("launch_coordination status=ready decisions=possible_after_quiescence");
        }

        state().log(&format!(
            "lifecycle_start service={} probe={} lipc_so={} pid={} runtime={runtime} exe={}",
            args.service,
            args.probe,
            args.lipc_so.display(),
            std::process::id(),
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|e| format!("unknown({e})"))
        ));

        let loaded = match LipcLib::load(&args.lipc_so) {
            Ok(l) => l,
            Err(e) => {
                state().log(&format!("lipc_load_failed err={e}"));
                eprintln!("lipc_load_failed: {e}");
                std::process::exit(1);
            }
        };
        let _ = LIB.set(loaded);

        let handle = match lib().open_ex(&args.service) {
            Ok(h) => h,
            Err(e) => {
                state().log(&format!("lipc_open_failed err={e}"));
                eprintln!("lipc_open_failed: {e}");
                std::process::exit(1);
            }
        };

        for (name, cb) in [
            ("load", Some(on_load as _)),
            ("go", Some(on_go as _)),
            ("pause", Some(on_pause as _)),
            ("unload", Some(on_unload as _)),
        ] {
            if let Err(e) = lib().register_string_setter(handle, name, cb, std::ptr::null_mut()) {
                state().log(&format!("register_failed prop={name} err={e}"));
                lib().close(handle);
                std::process::exit(1);
            }
            state().log(&format!("registered_prop prop={name}"));
        }

        if !args.probe {
            // Failure is not fatal: scribe-app's first-contact fail-safe still prevents any
            // invisible UI target from activating after a wake.
            // Install the monitor before subscribing so a transition delivered between the
            // subscription and the initial `state` read is observed, never lost.
            if args.experimental_display_monitor {
                *DISPLAY_MONITOR.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(DisplayMonitor::from_subscriptions(true, true));
            }
            let mut subscribed = [false; 2];
            for (i, event) in [EVENT_GOING_TO_SCREENSAVER, EVENT_EXITING_SCREENSAVER]
                .into_iter()
                .enumerate()
            {
                match lib().subscribe(handle, POWERD, event, Some(on_powerd_event as _)) {
                    Ok(()) => {
                        subscribed[i] = true;
                        state().log(&format!("subscribed source={POWERD} event={event}"));
                    }
                    Err(e) => state().log(&format!("subscribe_failed event={event} err={e}")),
                }
            }
            if args.experimental_display_monitor {
                let ready = subscribed[0] && subscribed[1];
                let power_state = if ready {
                    match lib().get_string(handle, POWERD, "state") {
                        Ok(value) => {
                            state().log(&format!("display_monitor_initial power_state={value}"));
                            Some(value)
                        }
                        Err(e) => {
                            state().log(&format!("display_monitor_initial_failed err={e}"));
                            None
                        }
                    }
                } else {
                    None
                };
                // Hold the child-supervisor lock (as relay does) so the seed is ordered with
                // relayed events and with snapshot delivery to a child.
                let _child = state().child.lock();
                let mut guard = DISPLAY_MONITOR.lock().unwrap_or_else(|p| p.into_inner());
                let monitor = guard.get_or_insert(DisplayMonitor::Unknown);
                if !ready {
                    *monitor = DisplayMonitor::Unavailable;
                }
                monitor.seed_from_power_state(power_state.as_deref());
                state().log(monitor.snapshot_line());
            }
        }

        if !args.probe {
            for event in crate::storage_transition::SUBSCRIBED_EVENTS {
                match lib().subscribe(handle, VOLUMD, event, Some(on_volumd_event as _)) {
                    Ok(()) => state().log(&format!("subscribed source={VOLUMD} event={event}")),
                    Err(e) => state().log(&format!(
                        "subscribe_failed source={VOLUMD} event={event} err={e}"
                    )),
                }
            }
        }

        let run = runresult_value(&args.service);
        if let Err(e) = lib().set_string(handle, APPMGRD, "runresult", &run) {
            state().log(&format!("runresult_failed err={e}"));
            lib().close(handle);
            std::process::exit(1);
        }
        state().log(&format!("runresult_set value={run}"));

        while !state().done.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }

        state().log(&format!(
            "lifecycle_exit load={} go={} pause={} unload={}",
            state().load_seen.load(Ordering::SeqCst),
            state().go_seen.load(Ordering::SeqCst),
            state().pause_seen.load(Ordering::SeqCst),
            state().unload_seen.load(Ordering::SeqCst)
        ));
        // U1B.1a: unload is acknowledged and the child reaped; moving RAM logs to storage here is
        // off the shutdown-critical path. Lines logged after this (post-shutdown work) stay in
        // RAM and are persisted by the next host startup.
        if let Some(logs) = RAM_LOGS.get() {
            for report in logs.flush() {
                state().log(&format!("{report} phase=exit"));
            }
        }
        // Post-shutdown path (not inside on_unload): host generation is still live for
        // DecisionBoundary confirmation; child is already reaped.
        // FT.5B.2b: never qualify or install against storage that is (or was this session) in
        // USB drive mode.
        let storage = STORAGE.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if storage.permits_post_shutdown_work() {
            run_post_shutdown_work();
        } else {
            state().log(&format!(
                "post_shutdown_skipped reason=storage_transition state={}",
                storage.label()
            ));
        }
        lib().close(handle);
        std::process::exit(0);
    }

    /// U1B.1 executable residency. Returns the runtime mode label when the host continues in
    /// this process image; on successful staging it does not return (same-PID re-exec).
    ///
    /// Policy (U1B.1a):
    /// - `staged`: running from a verified tmpfs generation.
    /// - `disabled`: explicit `--no-runtime-staging`.
    /// - `degraded reason=…`: environment prevented staging (runtime dir unusable, lock busy,
    ///   tmpfs I/O or memory exhaustion, exec failure). The installed, install-time-verified
    ///   binaries keep running from `/mnt/us` — today's production behavior — and the state is
    ///   logged explicitly so qualification can never mistake it for residency.
    /// - declined (exit 1, before any LIPC registration): the installed sources are unreadable or
    ///   changing (storage unavailable, install in progress) or a staged copy failed
    ///   verification. Continuing would execute from failing storage or past an integrity
    ///   anomaly.
    ///
    /// A malformed internal handoff fails closed.
    fn stage_runtime_or_continue(args: &Args) -> String {
        use crate::lipc::append_log_line;
        use crate::runtime_staging::{self, set_cloexec, validate_handoff, StageError};
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        if args.probe {
            return "probe".to_owned();
        }
        let log = |msg: String| append_log_line(&args.log_path, &msg);
        let degraded = |reason: &str, detail: String| {
            log(format!(
                "runtime_staging status=degraded reason={reason} executing_from=installed_storage detail={detail}"
            ));
            format!("degraded reason={reason}")
        };
        if let Some(handoff) = args.staged.as_ref() {
            let exe = std::env::current_exe().unwrap_or_default();
            let child = PathBuf::from(args.child_bin.as_deref().unwrap_or_default());
            if let Err(detail) =
                validate_handoff(&handoff.generation, &exe, &child, handoff.lease_fd)
            {
                log(format!(
                    "runtime_staging status=invalid_handoff action=exit detail={detail}"
                ));
                std::process::exit(1);
            }
            let _ = EVIDENCE_IDENTITY.set((
                handoff.installed_child.clone(),
                Some(handoff.installed_lifecycle.clone()),
            ));
            return "staged".to_owned();
        }
        let Some(runtime_dir) = args.runtime_dir.as_ref() else {
            log("runtime_staging status=disabled executing_from=installed_storage".to_owned());
            return "disabled".to_owned();
        };
        let Some(child_bin) = args.child_bin.as_ref() else {
            return degraded("no_child", String::new());
        };
        let installed_lifecycle = match std::env::current_exe() {
            Ok(path) => path,
            Err(e) => return degraded("current_exe", e.to_string()),
        };
        // /proc/self/exe is the inode actually executing, even if the path was replaced since.
        let staged = match runtime_staging::stage(
            runtime_dir,
            std::path::Path::new("/proc/self/exe"),
            std::path::Path::new(child_bin),
        ) {
            Ok(staged) => staged,
            Err(e @ (StageError::Source(_) | StageError::Verification(_))) => {
                log(format!(
                    "runtime_staging status=declined reason={} action=exit detail={e}",
                    e.reason()
                ));
                std::process::exit(1);
            }
            Err(e) => return degraded(e.reason(), e.to_string()),
        };
        log(format!(
            "runtime_staging status=ready outcome={} generation={} lifecycle_bytes={} app_bytes={} lifecycle_sha256={} app_sha256={} removed_generations={} removed_partials={} elapsed_ms={}",
            staged.outcome.as_str(),
            staged.generation.display(),
            staged.lifecycle_digest.bytes,
            staged.app_digest.bytes,
            staged.lifecycle_digest.sha256,
            staged.app_digest.sha256,
            staged.removed_generations,
            staged.removed_partials,
            staged.elapsed.as_millis()
        ));
        let lease_fd = staged.lease.as_raw_fd();
        if let Err(e) = set_cloexec(lease_fd, false) {
            return degraded("lease_fd", e.to_string());
        }
        let mut command = Command::new(&staged.lifecycle);
        command
            .arg("--host")
            .args(["--service", &args.service])
            .args(["--log", &args.log_path])
            .args(["--child-log", &args.child_log])
            .arg("--lipc-so")
            .arg(&args.lipc_so);
        if args.experimental_display_monitor {
            command.arg("--experimental-display-monitor");
        }
        match args.ram_log_dir.as_ref() {
            Some(dir) => command.arg("--ram-log-dir").arg(dir),
            None => command.arg("--no-ram-log"),
        };
        command
            .arg("--runtime-dir")
            .arg(runtime_dir)
            .arg("--staged-runtime")
            .arg(&staged.generation)
            .args(["--runtime-lease-fd", &lease_fd.to_string()])
            .arg("--installed-lifecycle")
            .arg(&installed_lifecycle)
            .args(["--installed-child", child_bin])
            .arg("--child")
            .arg(&staged.app)
            .arg("--")
            .args(&args.child_args)
            // Never keep the user store busy through the working directory.
            .current_dir("/");
        let error = command.exec();
        // exec failed: the original image continues, exactly as before U1B.1.
        let _ = set_cloexec(lease_fd, true);
        degraded("exec_failed", error.to_string())
    }

    fn run_post_shutdown_work() {
        let update_dir = PathBuf::from(DEFAULT_UPDATE_DIR);
        #[cfg(debug_assertions)]
        let update_dir = std::env::var_os("IGNITE_TEST_UPDATE_DIR")
            .map(PathBuf::from)
            .unwrap_or(update_dir);

        // 1) Reconcile interrupted qualification before any install attempt.
        let previous = update_dir
            .parent()
            .and_then(|state| state.parent())
            .map(|app| app.join("previous-release"))
            .unwrap_or_else(|| PathBuf::from("/mnt/us/scribe-app/previous-release"));
        if let Err(err) =
            crate::qualification::reconcile_interrupted_qualification(&update_dir, &previous)
        {
            state().log(&format!("qualify_reconcile_failed detail={err}"));
        }

        if !storage_permits_post_shutdown_step("install_or_qualify") {
            return;
        }

        // 2) Deferred install intent takes precedence (reauth + sealed exec).
        match crate::deferred_install::load_intent(&update_dir) {
            Ok(_) => {
                if !state().child_shutdown_confirmed.load(Ordering::SeqCst) {
                    state().log(
                        "deferred_install_skipped reason=child_shutdown_unconfirmed intent_preserved",
                    );
                    return;
                }
                match crate::deferred_install::run_deferred_install(
                    &update_dir,
                    &storage_permits_post_shutdown_step,
                ) {
                    Ok(()) => {}
                    Err(err) => state().log(&format!("deferred_install_failed detail={err}")),
                }
            }
            Err(crate::deferred_install::DeferredError::MissingIntent) => {
                // 3) Otherwise attempt scoped qualification while host generation is live.
                if let Err(err) = attempt_scoped_qualification(&update_dir, &previous) {
                    state().log(&format!("qualify_skipped_or_failed detail={err}"));
                }
            }
            Err(err) => state().log(&format!("install_intent_invalid detail={err}")),
        }
    }

    fn attempt_scoped_qualification(
        update_dir: &std::path::Path,
        previous: &std::path::Path,
    ) -> Result<(), String> {
        use crate::candidate_health::assess_promotion_under_boundary;

        let boundary = DecisionBoundary::acquire().map_err(|e| e.to_string())?;
        let launch_uuid = boundary.host_generation_launch_uuid();
        let report =
            assess_promotion_under_boundary(boundary.evidence_lock(), update_dir, &launch_uuid);
        let confirmation = boundary.confirm_generation().map_err(|e| e.to_string());
        let report = report.record_boundary_confirmation(&launch_uuid, confirmation);
        state().log(&format!(
            "qualify_assessment overall_exit={}",
            report.exit_code()
        ));
        report.scoped_qualification_eligible()?;
        if !storage_permits_post_shutdown_step("qualify_commit") {
            return Err("storage transition before commit; pending-health kept".to_owned());
        }
        crate::qualification::commit_qualification(update_dir, previous, "ignite-storage-v1")
            .map_err(|e| e.to_string())?;
        state().log("qualify_committed pending_health_retired");
        Ok(())
    }
}

#[cfg(unix)]
fn main() {
    #[cfg(debug_assertions)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(unix_main::TEST_PRODUCTION_GO_ARGUMENT))
    {
        unix_main::run_test_production_go_dispatch();
    }
    if let Some(result) = launch_gate::run_requested_command() {
        match result {
            Ok(exit_code) => std::process::exit(exit_code),
            Err(error) => {
                eprintln!("promotion_decision_boundary_failed: {error}");
                std::process::exit(error.exit_code());
            }
        }
    }
    if let Some(result) = updater_lock::run_requested_command() {
        match result {
            Ok(()) => std::process::exit(0),
            Err(error) => {
                eprintln!("updater_lock_failed: {error}");
                std::process::exit(error.exit_code());
            }
        }
    }
    #[cfg(debug_assertions)]
    if let Some(result) = deferred_install::run_requested_command() {
        match result {
            Ok(()) => std::process::exit(0),
            Err(error) => {
                eprintln!("deferred_install_failed: {error}");
                std::process::exit(1);
            }
        }
    }
    unix_main::run();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("scribe-lifecycle is Kindle/Linux-only");
    std::process::exit(1);
}
