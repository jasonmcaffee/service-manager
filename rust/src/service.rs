use crate::config::AppConfig;
use crate::db::Database;
use crate::error::{AppError, AppResult};
use crate::gpu::{assert_vram_available, cuda_device_conflict, command_cuda_device, effective_cuda_device, gpu_sweep_could_reap, parse_cuda_devices, reap_owned_gpu_orphans};
use crate::gpu_yield::{GpuYields, validate_unload_url};
use crate::logging::{append_service_event, cap_all_run_logs, read_run_log_from, read_service_events, run_log_path, run_log_size};
use crate::metrics::Metrics;
use crate::models::{ConfigSnapshot, ProfileOverrideMutation, ProfileServiceView, ProfileSwitchAction, ProfileSwitchStatus, ProfileView, ServiceMutation, ServiceRow, ServiceView};
use crate::process::{ProcessKind, ProcessSupervisor, wrapper_process};
use crate::system::{ListenerSnapshot, ProcessTable, ensure_wsl_port_proxy, is_wsl_proxy_pid, snapshot_listeners, snapshot_process_table};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant, SystemTime};
use tokio::time::sleep;

const NO_PORT_RETRY: Duration = Duration::from_secs(30 * 60);
const AUTO_RESTART_DELAYS: [Duration; 6] = [Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(30), Duration::from_secs(60), Duration::from_secs(120), Duration::from_secs(300)];
const BOOT_RETRY_DELAYS: [Duration; 3] = [Duration::from_secs(30), Duration::from_secs(90), Duration::from_secs(180)];

#[derive(Clone, Debug)]
struct RestartState {
    attempts: usize,
    next_attempt: Instant,
    healthy_since: Option<Instant>,
}

/// Shared application state with explicit domain and infrastructure boundaries.
#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub database: Arc<Database>,
    pub processes: ProcessSupervisor,
    pub metrics: Arc<Metrics>,
    boot_started: Arc<AtomicBool>,
    restart_state: Arc<Mutex<HashMap<String, RestartState>>>,
    /// Byte offset each service's output was last cleared at.
    ///
    /// Clearing cannot truncate the file — the running service's log pump owns the write handle —
    /// so "clear output" records where the caller cleared and reads from there, which is what the
    /// old in-memory ring buffer did. Reset on every start, when the log genuinely restarts.
    cleared_offsets: Arc<Mutex<HashMap<String, u64>>>,
    /// The most recent profile switch and its progress, or None before the first one.
    ///
    /// Doubles as the concurrency guard: a switch whose `finished_at` is still None owns the
    /// machine, and a second one is refused rather than interleaved (task-1753).
    profile_switch: Arc<Mutex<Option<ProfileSwitchStatus>>>,
    /// The services that gave their GPU memory to another one and may not start yet (task-3945).
    pub gpu_yields: Arc<GpuYields>,
}

/// Opens persistence, adopts live services, performs guarded boot startup, and starts reconciliation.
pub async fn initialize_state(config: AppConfig) -> anyhow::Result<AppState> {
    let database = Arc::new(Database::open(&config.database_path)?);
    let processes = ProcessSupervisor::new(config.clone(), database.clone());
    let state = AppState { config, database, processes, metrics: Arc::new(Metrics::new()), boot_started: Arc::new(AtomicBool::new(false)), restart_state: Arc::new(Mutex::new(HashMap::new())), cleared_offsets: Arc::new(Mutex::new(HashMap::new())), profile_switch: Arc::new(Mutex::new(None)), gpu_yields: Arc::new(GpuYields::default()) };
    state.warn_when_dashboard_build_is_missing();
    state.reconcile_once().await.map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if !state.config.passive && !state.config.skip_autostart {
        state.run_auto_start().await.map_err(|error| anyhow::anyhow!(error.to_string()))?;
        state.spawn_boot_retry_sweeps();
    }
    state.metrics.set_ready(true);
    state.spawn_reconcile_loop();
    Ok(state)
}

impl AppState {
    /// Returns all services hydrated with active-profile fields and current process state.
    pub fn list_service_views(&self) -> AppResult<Vec<ServiceView>> {
        let services = self.database.list_services()?;
        let override_map = self.active_override_map()?;
        Ok(services.into_iter().map(|service| {
            let override_entry = override_map.get(&service.id);
            self.hydrate_service(service, override_entry, false)
        }).collect())
    }

    /// Returns one hydrated service and its bounded output lines.
    pub fn get_service_view(&self, service_id: &str) -> AppResult<Option<ServiceView>> {
        let Some(service) = self.database.get_service(service_id)? else { return Ok(None) };
        let override_entry = self.database.active_override(service_id)?;
        Ok(Some(self.hydrate_service(service, override_entry.as_ref(), true)))
    }

    /// Creates a validated service and returns the same hydrated shape as subsequent reads.
    pub fn create_service(&self, mutation: &ServiceMutation, reason: &str, author: &str) -> AppResult<ServiceView> {
        validate_reason(reason, "create service")?;
        validate_unload_url(mutation.gpu_unload_url.as_ref().and_then(|value| value.as_deref()))?;
        validate_port(mutation.port.flatten())?;
        self.assert_unique_port(mutation.port.flatten(), None)?;
        validate_cuda_registration(mutation.cuda_device.as_ref().and_then(|value| value.as_deref()), mutation.command.as_deref().unwrap_or_default())?;
        let row = self.database.create_service(mutation, reason, author)?;
        let override_entry = self.database.active_override(&row.id)?;
        Ok(self.hydrate_service(row, override_entry.as_ref(), false))
    }

    /// Applies a validated partial update and preserves runtime state.
    pub fn update_service(&self, service_id: &str, mutation: &ServiceMutation, reason: &str, author: &str) -> AppResult<ServiceView> {
        validate_reason(reason, "update service")?;
        validate_unload_url(mutation.gpu_unload_url.as_ref().and_then(|value| value.as_deref()))?;
        let current = self.database.get_service(service_id)?.ok_or_else(|| AppError::NotFound("Service not found".into()))?;
        validate_port(mutation.port.flatten())?;
        self.assert_unique_port(mutation.port.flatten(), Some(service_id))?;
        let command = mutation.command.as_deref().unwrap_or(&current.command);
        let existing_registered = self.database.active_override(service_id)?.and_then(|entry| entry.cuda_device);
        let registered = mutation.cuda_device.clone().unwrap_or(existing_registered);
        validate_cuda_registration(registered.as_deref(), command)?;
        let row = self.database.update_service(service_id, mutation, reason, author, "update", None)?;
        let override_entry = self.database.active_override(service_id)?;
        Ok(self.hydrate_service(row, override_entry.as_ref(), false))
    }

    /// Deletes a service after its exact process is stopped and its immutable revision is recorded.
    pub async fn delete_service(&self, service_id: &str, reason: &str, author: &str) -> AppResult<()> {
        validate_reason(reason, "delete service")?;
        let service = self.database.get_service(service_id)?.ok_or_else(|| AppError::NotFound("Service not found".into()))?;
        if self.processes.is_running(service_id) { self.processes.stop(&service).await?; }
        self.database.delete_service(service_id, reason, author)
    }

    /// Restores one revision through normal update validation and records a forward revert revision.
    pub fn revert_service(&self, service_id: &str, revision_id: &str, reason: &str, author: &str) -> AppResult<serde_json::Value> {
        validate_reason(reason, "revert service")?;
        let revision = self.database.get_revision(service_id, revision_id)?.ok_or_else(|| AppError::NotFound("Revision not found for this service".into()))?;
        let snapshot_value = revision.snapshot.ok_or_else(|| AppError::Conflict("This revision has no configuration to restore (the service was deleted at that point).".into()))?;
        let snapshot: ConfigSnapshot = serde_json::from_value(snapshot_value).map_err(|error| AppError::internal("decoding revision snapshot for revert", error))?;
        let active = self.database.active_profile()?.ok_or_else(|| AppError::Conflict("No active run profile".into()))?;
        let cross_profile = snapshot.profile_id.as_deref().is_some_and(|profile_id| profile_id != active.id);
        let mutation = mutation_from_snapshot(&snapshot);
        let row = self.database.update_service(service_id, &mutation, reason, author, "revert", Some(revision_id))?;
        let override_entry = self.database.active_override(service_id)?;
        let service = self.hydrate_service(row, override_entry.as_ref(), false);
        let warning = cross_profile.then(|| format!("Profile-scoped values came from profile \"{}\" and were applied to active profile \"{}\".", snapshot.profile_name.unwrap_or_default(), active.name));
        Ok(serde_json::json!({"service":service,"revertedFrom":revision_id,"crossProfile":cross_profile,"warning":warning}))
    }

    /// Starts a service after exact-port, owned-orphan, and VRAM admission checks.
    ///
    /// Services marked with `gpuUnloadUrl` give their memory back before a start is refused for lack
    /// of it, and stay off the card while this one starts and for a while after (task-3945).
    pub async fn start_service(&self, service_id: &str) -> AppResult<serde_json::Value> {
        self.require_active_mode("start services")?;
        let service = self.database.get_service(service_id)?.ok_or_else(|| AppError::NotFound("Service not found".into()))?;
        self.assert_not_yielding(&service)?;
        let result = self.admit_and_start(&service).await;
        self.end_yields_after_start(&service, result.is_ok());
        result
    }

    /// Runs the admission checks of a start and then starts the process.
    /// @param service - the service, which is allowed to start
    async fn admit_and_start(&self, service: &ServiceRow) -> AppResult<serde_json::Value> {
        let service_id = service.id.as_str();
        let registered = self.database.active_override(service_id)?.and_then(|entry| entry.cuda_device);
        // A registration that disagrees with a pin the command hard-codes has to be said out loud
        // in the place a person looks. Without it the guard silently polices a different card from
        // the one the process gets, which is exactly what task-1493 was raised for.
        if let Some(conflict) = cuda_device_conflict(registered.as_deref(), &service.command) {
            tracing::warn!(service = %service.name, %conflict, "service GPU registration disagrees with its command");
            let _ = append_service_event(&self.config.runtime_root, service_id, &conflict);
        }
        if !self.processes.is_running(service_id) {
            self.reap_gpu_orphans(service, registered.as_deref()).await?;
            self.make_room(service, registered.as_deref()).await?;
            let occupants = self.gpu_occupants(service_id)?;
            assert_vram_available(service, registered.as_deref(), &occupants).await.map_err(|error| {
                let _ = append_service_event(&self.config.runtime_root, service_id, &format!("START REFUSED. {error}"));
                error
            })?;
        }
        self.processes.free_port(service).await?;
        self.database.set_desired_status(service_id, "running")?;
        let environment = self.service_environment(service, registered.as_deref());
        // The wrapper truncates the run log, so a clear recorded against the previous run's bytes
        // would hide the new run's output.
        self.cleared_offsets.lock().remove(service_id);
        let process = self.processes.start(service, &environment).await?;
        if let Some(port) = service.port.and_then(|value| u16::try_from(value).ok()).filter(|_| service.wsl) { ensure_wsl_port_proxy(port).await?; }
        self.metrics.note_start();
        Ok(serde_json::json!({"id":service_id,"status":process.status,"pid":process.pid}))
    }

    /// Deliberately stops a service and performs a scoped GPU orphan sweep.
    pub async fn stop_service(&self, service_id: &str) -> AppResult<serde_json::Value> {
        self.require_active_mode("stop services")?;
        let service = self.database.get_service(service_id)?.ok_or_else(|| AppError::NotFound("Service not found".into()))?;
        let process = self.processes.stop(&service).await?;
        let registered = self.database.active_override(service_id)?.and_then(|entry| entry.cuda_device);
        let notes = self.reap_gpu_orphans(&service, registered.as_deref()).await?;
        self.metrics.note_stop();
        Ok(serde_json::json!({"id":service_id,"status":process.status,"pid":process.pid,"vramNotes":notes}))
    }

    /// Restarts a service through the same guarded stop and start paths.
    pub async fn restart_service(&self, service_id: &str) -> AppResult<serde_json::Value> {
        let _ = self.stop_service(service_id).await?;
        sleep(Duration::from_millis(500)).await;
        let result = self.start_service(service_id).await?;
        self.metrics.note_restart();
        Ok(result)
    }

    /// Runs one lifecycle action on a task that the calling connection cannot cancel.
    ///
    /// The control handler used to await `start_service` inside the request future, so a caller that
    /// gave up took the action down with it: hyper drops the connection task when the client
    /// disconnects, that drops the handler future, and the start was cancelled at whatever await it
    /// had reached. `deploy-prod.ps1` gave up after 30s on a cutover start that the loaded box needed
    /// longer than that for, and the abort landed after `start_service` had recorded
    /// `desiredStatus: running` but before the wrapper was spawned, leaving prod `stopped` with no PID
    /// and no auto-restart to recover it - three measured outages on task-1974. Owning the work here
    /// means a caller timeout can only lose the ANSWER, never the action.
    /// @param service_id - the service the action applies to
    /// @param action - `start`, `stop`, or `restart`, already validated by the caller
    pub fn spawn_control_action(&self, service_id: &str, action: &str) -> tokio::task::JoinHandle<AppResult<serde_json::Value>> {
        let state = self.clone();
        let service_id = service_id.to_owned();
        let action = action.to_owned();
        tokio::spawn(async move {
            match action.as_str() {
                "start" => state.start_service(&service_id).await,
                "stop" => state.stop_service(&service_id).await,
                "restart" => state.restart_service(&service_id).await,
                other => Err(AppError::BadRequest(format!("Invalid action {other}"))),
            }
        })
    }

    /// Describes a lifecycle action that is still running, using the status already persisted for it.
    ///
    /// Answering an unfinished action needs a status a caller can act on rather than an invented one,
    /// so this reports what the manager currently believes about the process. `start` writes
    /// `starting` to the database before it spawns, so a slow start reads as `starting` here.
    /// @param service_id - the service whose action is still running
    /// @param action - the action that has not finished yet
    pub fn pending_control_snapshot(&self, service_id: &str, action: &str) -> serde_json::Value {
        let tracked = self.processes.status(service_id);
        let row = self.database.get_service(service_id).ok().flatten();
        let status = tracked.as_ref().map(|value| value.status.clone())
            .or_else(|| row.as_ref().map(|value| value.status.clone()))
            .unwrap_or_else(|| "starting".into());
        let pid = tracked.and_then(|value| value.pid).map(i64::from).or_else(|| row.and_then(|value| value.pid));
        serde_json::json!({"id":service_id,"status":status,"pid":pid,"accepted":true,"action":action})
    }

    /// Starts each active-profile boot service once and skips adopted/running entries.
    pub async fn run_auto_start(&self) -> AppResult<serde_json::Value> {
        self.require_active_mode("run startup services")?;
        if self.boot_started.swap(true, Ordering::SeqCst) { return Ok(serde_json::json!({"alreadyStarted":true,"results":[]})); }
        let Some(profile) = self.database.active_profile()? else { return Ok(serde_json::json!({"alreadyStarted":false,"results":[]})) };
        let mut results = Vec::new();
        for entry in profile.services.into_iter().filter(|entry| entry.start_on_boot) {
            if self.processes.is_running(&entry.service_id) {
                results.push(serde_json::json!({"id":entry.service_id,"name":entry.service.name,"status":"already_running"}));
                continue;
            }
            self.database.set_desired_status(&entry.service_id, "running")?;
            match self.start_service(&entry.service_id).await {
                Ok(_) => results.push(serde_json::json!({"id":entry.service_id,"name":entry.service.name,"status":"started"})),
                Err(error) => results.push(serde_json::json!({"id":entry.service_id,"name":entry.service.name,"status":"error","error":error.to_string()})),
            }
            sleep(Duration::from_millis(250)).await;
        }
        Ok(serde_json::json!({"alreadyStarted":false,"results":results}))
    }

    /// Schedules bounded boot-recovery sweeps without holding up readiness or process shutdown.
    fn spawn_boot_retry_sweeps(&self) {
        for (index, delay) in BOOT_RETRY_DELAYS.into_iter().enumerate() {
            let state = self.clone();
            tokio::spawn(async move {
                sleep(delay).await;
                if let Err(error) = state.retry_failed_boot_services(index + 1).await { tracing::error!(attempt = index + 1, %error, "boot retry sweep failed"); }
            });
        }
    }

    /// Re-attempts only boot-managed services that remain desired-running and unadopted.
    async fn retry_failed_boot_services(&self, attempt: usize) -> AppResult<()> {
        let Some(profile) = self.database.active_profile()? else { return Ok(()) };
        let services = self.database.list_services()?;
        let running = services.iter().filter(|service| self.processes.is_running(&service.id)).map(|service| service.id.clone()).collect::<HashSet<_>>();
        let candidates = boot_retry_candidates(&services, &profile, &running);
        for service_id in candidates {
            let _ = append_service_event(&self.config.runtime_root, &service_id, &format!("Boot retry attempt {attempt}."));
            if let Err(error) = self.start_service(&service_id).await { tracing::warn!(attempt, %service_id, %error, "boot retry start failed"); }
            sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    }

    /// Switches active profiles immediately and applies the stop-then-start plan in the background.
    ///
    /// Every stop and start used to run inside this request. On this box a full switch is minutes
    /// of nvidia-smi probes, process-table snapshots, taskkills and spawns, so the caller got no
    /// answer for the whole of it: the profile dropdown kept showing the profile being left even
    /// though the active row had already flipped, and the service cards - which poll every two
    /// seconds - moved underneath it. Clicking the dropdown again then passed the client's
    /// "already active?" check and fired a SECOND switch, which computed its plan against the
    /// already-mutated active row and restarted llama.cpp underneath the first switch's in-flight
    /// start. That is task-1753's "llama.cpp just sat thinking forever".
    ///
    /// So the active profile is flipped and returned at once, the plan is computed ONCE, and a
    /// background task applies it while `profile_switch_status` reports progress. A second switch
    /// is refused with a conflict while one is still applying, rather than being interleaved.
    pub async fn switch_profile(&self, profile_id: &str) -> AppResult<serde_json::Value> {
        self.require_active_mode("switch profiles")?;
        let previous = self.database.active_profile()?.ok_or_else(|| AppError::Conflict("No active profile".into()))?;
        let next = self.database.get_profile(profile_id)?.ok_or_else(|| AppError::NotFound(format!("Profile not found: {profile_id}")))?;
        let actions = self.profile_actions(&previous, &next)?;
        // Claimed before the active row moves, so a second click can never start a second plan.
        self.claim_profile_switch(&next, &actions)?;
        let profile = match self.database.set_active_profile(profile_id) {
            Ok(profile) => profile,
            Err(error) => { self.release_profile_switch(); return Err(error); }
        };
        let status = self.profile_switch_status();
        let state = self.clone();
        let plan = actions.clone();
        let profile_name = profile.name.clone();
        tokio::spawn(async move { state.apply_profile_plan(plan, &profile_name).await; });
        Ok(serde_json::json!({"profile":profile,"startedServices":planned_service_results(&actions, &self.database),"switch":status,"applying":true}))
    }

    /// Records the plan as the in-flight switch, refusing to start a second one over the top.
    ///
    /// A claim older than `STALE_SWITCH_AFTER` is treated as finished. Without that a single
    /// applier that never returned would refuse every future switch for the life of the process,
    /// which is a worse failure than the interleaving this guard exists to prevent.
    fn claim_profile_switch(&self, next: &ProfileView, actions: &[(String, String)]) -> AppResult<()> {
        let mut slot = self.profile_switch.lock();
        if let Some(existing) = slot.as_ref().filter(|status| status.finished_at.is_none() && !switch_claim_is_stale(status)) {
            return Err(AppError::Conflict(format!("A switch to \"{}\" is still being applied ({} of {} services done). Wait for it to finish.", existing.profile_name, existing.completed, existing.total)));
        }
        let services = actions.iter().map(|(service_id, action)| ProfileSwitchAction {
            id: service_id.clone(),
            name: self.database.get_service(service_id).ok().flatten().map(|service| service.name).unwrap_or_else(|| service_id.clone()),
            action: action.clone(),
            status: "pending".into(),
            error: None,
        }).collect::<Vec<_>>();
        *slot = Some(ProfileSwitchStatus { profile_id: next.id.clone(), profile_name: next.name.clone(), started_at: now_iso(), finished_at: None, total: services.len(), completed: 0, current: None, services });
        Ok(())
    }

    /// Clears an unstarted claim when the switch could not be committed.
    fn release_profile_switch(&self) {
        let mut slot = self.profile_switch.lock();
        if slot.as_ref().is_some_and(|status| status.finished_at.is_none()) { *slot = None; }
    }

    /// Returns the most recent profile switch and its progress, for the UI's switching indicator.
    pub fn profile_switch_status(&self) -> Option<ProfileSwitchStatus> { self.profile_switch.lock().clone() }

    /// Applies the planned stops, then the starts and restarts, recording progress as it goes.
    ///
    /// Stops run first, then restarts, then starts, so a card is free before anything is admitted
    /// against it: a restart may take a service off the card that a start needs (task-3885). Each action
    /// is isolated: one service failing to start must not abandon the rest of the profile.
    /// @param actions - the plan computed once at switch time, as (service id, action) pairs
    async fn apply_profile_plan(&self, actions: Vec<(String, String)>, profile_name: &str) {
        for (service_id, action) in &ordered_profile_plan(actions) {
            self.note_switch_progress(service_id, "running", None);
            let result = self.apply_profile_action(service_id, action, profile_name).await;
            let error = result.get("error").and_then(|value| value.as_str()).map(str::to_owned);
            let status = result.get("status").and_then(|value| value.as_str()).unwrap_or("error").to_owned();
            self.note_switch_progress(service_id, &status, error);
        }
        let mut slot = self.profile_switch.lock();
        if let Some(status) = slot.as_mut().filter(|status| status.finished_at.is_none()) { status.current = None; status.finished_at = Some(now_iso()); }
    }

    /// Updates one service's entry in the in-flight switch status.
    /// @param outcome - `running` while in flight, then the action's own result status
    fn note_switch_progress(&self, service_id: &str, outcome: &str, error: Option<String>) {
        let mut slot = self.profile_switch.lock();
        let Some(status) = slot.as_mut().filter(|status| status.finished_at.is_none()) else { return };
        let Some(entry) = status.services.iter_mut().find(|entry| entry.id == service_id) else { return };
        entry.status = outcome.to_owned();
        entry.error = error;
        if outcome == "running" { status.current = Some(entry.name.clone()); } else { status.completed += 1; }
    }

    /// Updates a profile override after reason and command-pin validation.
    pub fn update_profile_override(&self, profile_id: &str, service_id: &str, mutation: &ProfileOverrideMutation, reason: &str, author: &str) -> AppResult<serde_json::Value> {
        validate_reason(reason, "change profile settings for service")?;
        let service = self.database.get_service(service_id)?.ok_or_else(|| AppError::NotFound("Service not found".into()))?;
        validate_cuda_registration(mutation.cuda_device.as_ref().and_then(|value| value.as_deref()), &service.command)?;
        let override_entry = self.database.update_profile_override(profile_id, service_id, mutation.cuda_device.clone(), mutation.start_on_boot, mutation.auto_restart, reason, author)?;
        serde_json::to_value(override_entry).map_err(|error| AppError::internal("serializing profile override", error))
    }

    /// Performs one OS-to-database reconcile pass with exact port and PID claims.
    pub async fn reconcile_once(&self) -> AppResult<()> {
        let snapshot = snapshot_listeners().await;
        let mut services = self.database.list_services()?;
        let active = self.database.active_profile()?;
        let boot_ids = active.as_ref().map(|profile| profile.services.iter().filter(|entry| entry.start_on_boot).map(|entry| entry.service_id.clone()).collect::<HashSet<_>>()).unwrap_or_default();
        services.sort_by_key(|service| !boot_ids.contains(&service.id));
        let mut claimed_ports = HashSet::new();
        let mut claimed_pids = HashSet::new();
        // Needed to tell a real Windows listener from WSL's forwarding proxy. Best-effort: when the
        // probe fails the pass still runs, it just cannot spot a proxy PID this tick.
        let table = snapshot_process_table().await.unwrap_or_default();
        for service in &services { self.reconcile_service(service, &snapshot, &table, &mut claimed_ports, &mut claimed_pids)?; }
        if !self.config.passive { self.supervise_auto_restart(&services, active.as_ref()).await; }
        cap_all_run_logs(&self.config.runtime_root)?;
        self.metrics.note_reconcile();
        Ok(())
    }

    /// Records that a caller cleared this service's output, without fighting the log's write handle.
    ///
    /// The pump the running service pipes through holds the only write handle, so `File::create`
    /// against it fails with a sharing violation — which is why this endpoint returned 500 for
    /// every running service. Anchoring the clear to the current length reproduces the old
    /// behaviour exactly: the file is left alone and the output reads empty from here on.
    /// @param service_id - the service whose output should read as cleared
    pub fn clear_service_output(&self, service_id: &str) {
        self.cleared_offsets.lock().insert(service_id.to_owned(), run_log_size(&self.config.runtime_root, service_id));
    }

    /// Returns the byte offset this service's output was last cleared at.
    fn cleared_offset(&self, service_id: &str) -> u64 {
        self.cleared_offsets.lock().get(service_id).copied().unwrap_or(0)
    }

    /// Reads bounded run output and durable event history for the output endpoint.
    pub fn service_output(&self, service_id: &str) -> AppResult<serde_json::Value> {
        let output = read_run_log_from(&self.config.runtime_root, service_id, self.cleared_offset(service_id), 1000)?;
        let events = read_service_events(&self.config.runtime_root, service_id, 12)?;
        let process = self.processes.status(service_id);
        Ok(serde_json::json!({"output":output,"events":events,"status":process.as_ref().map(|value| value.status.as_str()).unwrap_or("stopped"),"pid":process.and_then(|value| value.pid)}))
    }

    /// Returns low-cardinality Prometheus metrics for the native manager.
    pub fn rendered_metrics(&self) -> AppResult<String> {
        let services = self.database.list_services()?;
        let running = services.iter().filter(|service| self.processes.is_running(&service.id)).count();
        Ok(self.metrics.render(services.len(), running))
    }

    /// Hydrates effective profile and process fields for one persistent service row.
    fn hydrate_service(&self, service: ServiceRow, override_entry: Option<&crate::models::ProfileServiceView>, include_output: bool) -> ServiceView {
        let registered = override_entry.and_then(|entry| entry.cuda_device.clone());
        let tracked = self.processes.status(&service.id);
        let output = include_output.then(|| read_run_log_from(&self.config.runtime_root, &service.id, self.cleared_offset(&service.id), 1000).unwrap_or_default());
        ServiceView { id: service.id, name: service.name, description: service.description, command: service.command.clone(), port: service.port, no_port: service.no_port, wsl: service.wsl, cuda_device: effective_cuda_device(registered.as_deref(), &service.command), registered_cuda_device: registered.clone(), cuda_device_source: if command_cuda_device(&service.command).is_some() { "command".into() } else { "profile".into() }, cuda_device_conflict: cuda_device_conflict(registered.as_deref(), &service.command), min_free_vram_mb: service.min_free_vram_mb, gpu_unload_url: service.gpu_unload_url, start_on_boot: override_entry.map(|entry| entry.start_on_boot).unwrap_or(false), auto_restart: override_entry.map(|entry| entry.auto_restart).unwrap_or(false), pid: tracked.as_ref().and_then(|value| value.pid).map(i64::from).or(service.pid), status: tracked.map(|value| value.status).unwrap_or(service.status), desired_status: service.desired_status, created_at: service.created_at, updated_at: service.updated_at, output }
    }

    /// Reconciles one service against a shared listener snapshot and claim set.
    fn reconcile_service(&self, service: &ServiceRow, snapshot: &ListenerSnapshot, table: &ProcessTable, claimed_ports: &mut HashSet<u16>, claimed_pids: &mut HashSet<(ProcessKind, u32)>) -> AppResult<()> {
        let Some(port) = service.port.and_then(|value| u16::try_from(value).ok()) else { return self.reconcile_no_port(service, table) };
        if self.processes.status(&service.id).is_some_and(|process| process.kind == ProcessKind::Spawned && process.status == "running") { claimed_ports.insert(port); return Ok(()); }
        if claimed_ports.contains(&port) { return self.processes.mark_stopped(service, "another service claimed its port first") }
        let candidate = listener_candidate(service, port, snapshot, table);
        if let Some((kind, pid)) = candidate {
            if claimed_pids.contains(&(kind.clone(), pid)) { return self.processes.mark_stopped(service, "another service claimed its process first") }
            claimed_ports.insert(port);
            claimed_pids.insert((kind.clone(), pid));
            if self.processes.status(&service.id).is_none_or(|process| process.pid != Some(pid) || process.status != "running") { self.processes.adopt(&service.id, Some(pid), kind)?; }
        } else if snapshot_available(service, snapshot) && (service.status == "running" || self.processes.is_running(&service.id)) {
            self.processes.mark_stopped(service, "nothing is listening on its port any more")?;
        }
        Ok(())
    }

    /// Reconciles a service without a port by its wrapper process.
    ///
    /// The age of its log used to decide. A NInfer that had died was then shown as running for 30
    /// minutes, and one that had been quiet for 30 minutes as stopped, so a profile switch left it on
    /// the card (task-3885). The exit watcher already follows a service that this manager started.
    fn reconcile_no_port(&self, service: &ServiceRow, table: &ProcessTable) -> AppResult<()> {
        let tracked = self.processes.status(&service.id);
        let running = tracked.as_ref().is_some_and(|process| process.status == "running");
        if running && tracked.as_ref().is_some_and(|process| process.kind == ProcessKind::Spawned) { return Ok(()); }
        // An empty table means the probe failed, which says nothing about the service.
        if table.command_by_pid.is_empty() { return Ok(()); }
        // Read again, because a stop can have run since this pass listed the services.
        let wanted = self.database.get_service(&service.id)?.is_some_and(|current| current.desired_status != "stopped");
        match no_port_process(wanted, wrapper_process(&service.id, table)) {
            Some(pid) if !running || tracked.is_some_and(|process| process.pid != Some(pid)) => self.processes.adopt(&service.id, Some(pid), ProcessKind::NoPortAdopted),
            None if running || service.status == "running" => self.processes.mark_stopped(service, "it has no process any more"),
            _ => Ok(()),
        }
    }

    /// Starts a background reconcile loop whose ticks never overlap.
    fn spawn_reconcile_loop(&self) {
        let state = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(state.config.reconcile_interval_seconds));
            interval.tick().await;
            loop {
                interval.tick().await;
                if let Err(error) = state.reconcile_once().await { state.metrics.note_reconcile_error(); tracing::error!(%error, "reconcile tick failed"); }
            }
        });
    }

    /// Returns active-profile overrides keyed by service ID without per-service queries.
    fn active_override_map(&self) -> AppResult<HashMap<String, crate::models::ProfileServiceView>> {
        Ok(self.database.active_profile()?.map(|profile| profile.services.into_iter().map(|entry| (entry.service_id.clone(), entry)).collect()).unwrap_or_default())
    }

    /// Prevents passive shadow instances from changing real process or desired-state intent.
    fn require_active_mode(&self, action: &str) -> AppResult<()> {
        if self.config.passive { return Err(AppError::Conflict(format!("Passive shadow mode cannot {action}."))); }
        Ok(())
    }

    /// Ensures an explicit port is valid and unique among other services.
    fn assert_unique_port(&self, port: Option<i64>, exclude_id: Option<&str>) -> AppResult<()> {
        let Some(port) = port else { return Ok(()) };
        let conflicts = self.database.services_by_port(port)?.into_iter().filter(|(id, _)| Some(id.as_str()) != exclude_id).map(|(_, name)| name).collect::<Vec<_>>();
        if conflicts.is_empty() { return Ok(()) }
        Err(AppError::Conflict(format!("Port {port} is already used by: {}. Two services on the same port will cause adoption conflicts.", conflicts.join(", "))))
    }

    /// Builds PORT and CUDA_DEVICE environment values for a configured service.
    fn service_environment(&self, service: &ServiceRow, registered: Option<&str>) -> HashMap<String, String> {
        let mut environment = HashMap::new();
        if let Some(port) = service.port { environment.insert("PORT".into(), port.to_string()); }
        if let Some(cuda) = registered { environment.insert("CUDA_DEVICE".into(), cuda.into()); }
        environment
    }

    /// Maps currently running registered services to their effective GPU devices.
    fn gpu_occupants(&self, exclude_service_id: &str) -> AppResult<HashMap<u32, Vec<String>>> {
        let override_map = self.active_override_map()?;
        let mut occupants = HashMap::<u32, Vec<String>>::new();
        for service in self.database.list_services()? {
            if service.id == exclude_service_id || !self.processes.is_running(&service.id) { continue; }
            let registered = override_map.get(&service.id).and_then(|entry| entry.cuda_device.as_deref());
            for device in effective_cuda_device(registered, &service.command).map(|value| parse_cuda_devices(&value)).unwrap_or_default() { occupants.entry(device).or_default().push(service.name.clone()); }
        }
        Ok(occupants)
    }

    /// Returns the running services that can be asked for their memory on the given cards.
    /// @param cards - the cards that have too little free memory
    /// @param exclude_service_id - the service that is about to start
    pub fn running_marked_services(&self, cards: &[u32], exclude_service_id: &str) -> AppResult<Vec<ServiceRow>> {
        let override_map = self.active_override_map()?;
        Ok(self.database.list_services()?.into_iter().filter(|service| {
            if service.gpu_unload_url.is_none() || service.id == exclude_service_id || !self.processes.is_running(&service.id) { return false; }
            let registered = override_map.get(&service.id).and_then(|entry| entry.cuda_device.as_deref());
            effective_cuda_device(registered, &service.command).is_some_and(|value| parse_cuda_devices(&value).iter().any(|card| cards.contains(card)))
        }).collect())
    }

    /// Performs the scoped GPU orphan sweep for a service by id, for callers that only have a port.
    ///
    /// Killing the PID on a port is not the same as freeing the card: kill-port reported success on
    /// 8080 while a different `llama-server.exe` still held 30 GB on GPU 1 (task-1493), so the
    /// explicit Kill Port action sweeps the owning service's cards exactly as a stop does.
    /// @param service - the registered service that owns the port that was just freed
    pub async fn sweep_owner_gpu(&self, service: &ServiceRow) -> Vec<String> {
        let registered = self.database.active_override(&service.id).ok().flatten().and_then(|entry| entry.cuda_device);
        match self.reap_gpu_orphans(service, registered.as_deref()).await {
            Ok(notes) => notes,
            Err(error) => { tracing::warn!(service = %service.name, %error, "post-kill VRAM sweep failed"); Vec::new() }
        }
    }

    /// Performs the scoped GPU orphan sweep and writes each decision to durable service events.
    ///
    /// The two snapshots below are the most expensive thing in a start (a PowerShell `Get-CimInstance
    /// Win32_Process` measures 396ms idle and is capped at 8s), and `reap_owned_gpu_orphans` discards
    /// both immediately for a service that is pinned to no card or launches no named executable - which
    /// is most of them, `AI Service` included. Deciding that here took the start path from five
    /// process-table snapshots to three, and its worst case from about 40s to about 24s (task-1974).
    async fn reap_gpu_orphans(&self, service: &ServiceRow, registered: Option<&str>) -> AppResult<Vec<String>> {
        if !gpu_sweep_could_reap(service, registered) { return Ok(Vec::new()); }
        let table = snapshot_process_table().await?;
        let protected = self.processes.protected_pids(service).await?;
        let notes = reap_owned_gpu_orphans(service, registered, &self.database.list_services()?, &table, &protected).await?;
        for note in &notes { append_service_event(&self.config.runtime_root, &service.id, note)?; }
        Ok(notes)
    }

    /// Computes start, stop, restart, or noop actions between two profile configurations.
    fn profile_actions(&self, previous: &ProfileView, next: &ProfileView) -> AppResult<Vec<(String, String)>> {
        let services = self.database.list_services()?;
        let previous_map = previous.services.iter().map(|entry| (entry.service_id.as_str(), entry)).collect::<HashMap<_, _>>();
        let next_map = next.services.iter().map(|entry| (entry.service_id.as_str(), entry)).collect::<HashMap<_, _>>();
        Ok(services.into_iter().filter_map(|service| {
            if service.name.to_ascii_lowercase().contains("terminal daemon") { return None; }
            let prior = previous_map.get(service.id.as_str());
            let after = next_map.get(service.id.as_str());
            let running = self.processes.is_running(&service.id);
            let action = profile_action(running, prior.copied(), after.copied())?;
            Some((service.id, action.into()))
        }).collect())
    }

    /// Applies one profile action and returns an error-bearing result without aborting other services.
    async fn apply_profile_action(&self, service_id: &str, action: &str, profile_name: &str) -> serde_json::Value {
        let service_name = self.database.get_service(service_id).ok().flatten().map(|service| service.name).unwrap_or_else(|| service_id.into());
        let _ = append_service_event(&self.config.runtime_root, service_id, &format!("Profile switch: performing {action} (switching to profile \"{profile_name}\")."));
        let result = match action { "stop" => self.stop_service(service_id).await, "start" => self.start_when_card_is_free(service_id).await, "restart" => match self.stop_service(service_id).await { Ok(_) => self.start_when_card_is_free(service_id).await, Err(error) => Err(error) }, _ => Ok(serde_json::json!({})) };
        match result { Ok(_) => serde_json::json!({"id":service_id,"name":service_name,"status":format!("{action}ed")}), Err(error) => serde_json::json!({"id":service_id,"name":service_name,"status":"error","error":error.to_string()}) }
    }

    /// Starts a service of a profile switch once its card has the memory it needs.
    ///
    /// The services that the switch has just stopped can take some seconds to give their memory back,
    /// longest for one inside WSL, and a start that is refused meanwhile is not tried again. After
    /// `SWITCH_MEMORY_WAIT` the start is made anyway and reports its own refusal (task-3885).
    /// @param service_id - the service to start
    async fn start_when_card_is_free(&self, service_id: &str) -> AppResult<serde_json::Value> {
        let (begin, deadline) = (Instant::now(), Instant::now() + SWITCH_MEMORY_WAIT);
        while let Some(service) = self.database.get_service(service_id)?.filter(|_| !self.processes.is_running(service_id) && Instant::now() < deadline) {
            let registered = self.database.active_override(service_id)?.and_then(|entry| entry.cuda_device);
            if assert_vram_available(&service, registered.as_deref(), &HashMap::new()).await.is_ok() { break; }
            // The memory did not come back from the services that stopped, so the marked ones are asked.
            if begin.elapsed() >= SWITCH_ASK_AFTER { self.make_room(&service, registered.as_deref()).await?; }
            sleep(Duration::from_secs(1)).await;
        }
        self.start_service(service_id).await
    }

    /// Supervises opted-in services with bounded backoff after reconciliation settles their state.
    async fn supervise_auto_restart(&self, services: &[ServiceRow], active: Option<&ProfileView>) {
        let auto_restart = active.map(|profile| profile.services.iter().filter(|entry| entry.auto_restart).map(|entry| entry.service_id.as_str()).collect::<HashSet<_>>()).unwrap_or_default();
        for service in services {
            if self.processes.is_running(&service.id) {
                let mut states = self.restart_state.lock();
                let state = states.entry(service.id.clone()).or_insert(RestartState { attempts: 0, next_attempt: Instant::now(), healthy_since: Some(Instant::now()) });
                if state.healthy_since.is_none() { state.healthy_since = Some(Instant::now()); }
                if state.healthy_since.is_some_and(|since| since.elapsed() >= Duration::from_secs(120)) { state.attempts = 0; state.next_attempt = Instant::now() + AUTO_RESTART_DELAYS[0]; }
                continue;
            }
            if !auto_restart.contains(service.id.as_str()) || service.desired_status != "running" { self.restart_state.lock().remove(&service.id); continue; }
            let log_age = run_log_path(&self.config.runtime_root, &service.id).metadata().ok().and_then(|metadata| metadata.modified().ok()).and_then(|modified| SystemTime::now().duration_since(modified).ok());
            if no_port_restart_waits(service, log_age) { continue; }
            let due = { let mut states = self.restart_state.lock(); let state = states.entry(service.id.clone()).or_insert(RestartState { attempts: 0, next_attempt: Instant::now() + AUTO_RESTART_DELAYS[0], healthy_since: None }); if state.healthy_since.take().is_some() { state.next_attempt = Instant::now() + AUTO_RESTART_DELAYS[state.attempts.min(AUTO_RESTART_DELAYS.len() - 1)]; } Instant::now() >= state.next_attempt };
            if !due { continue; }
            let _ = append_service_event(&self.config.runtime_root, &service.id, "Auto-restart attempt after unexpected stop.");
            let result = self.start_service(&service.id).await;
            let mut states = self.restart_state.lock();
            let state = states.entry(service.id.clone()).or_insert(RestartState { attempts: 0, next_attempt: Instant::now(), healthy_since: None });
            if result.is_ok() { state.healthy_since = Some(Instant::now()); } else { state.attempts += 1; state.next_attempt = Instant::now() + AUTO_RESTART_DELAYS[state.attempts.min(AUTO_RESTART_DELAYS.len() - 1)]; }
        }
    }
}

/// How long a start in a profile switch waits for the stopped services to give their memory back.
const SWITCH_MEMORY_WAIT: Duration = Duration::from_secs(60);
/// How long a start in a profile switch waits before it asks the services marked with `gpuUnloadUrl` to unload.
const SWITCH_ASK_AFTER: Duration = Duration::from_secs(10);

/// Decides what a profile switch does with one service, or `None` for nothing.
///
/// A running service whose card differs between the two profiles is restarted even when neither
/// profile starts it at boot. It used to stay on its old card, so a language model that needed that
/// card could not start (task-3885).
/// @param running - whether the service runs now
/// @param prior - its settings in the profile that is left
/// @param after - its settings in the profile that comes
fn profile_action(running: bool, prior: Option<&ProfileServiceView>, after: Option<&ProfileServiceView>) -> Option<&'static str> {
    let card = |entry: Option<&ProfileServiceView>| entry.and_then(|entry| entry.cuda_device.clone());
    let (prior_managed, next_managed) = (prior.is_some_and(|entry| entry.start_on_boot), after.is_some_and(|entry| entry.start_on_boot));
    let changed = card(prior) != card(after);
    let moved = changed && card(prior).is_some() && card(after).is_some();
    if running && prior_managed && !next_managed { return Some("stop"); }
    if running && (changed && next_managed || moved) { return Some("restart"); }
    (!running && next_managed).then_some("start")
}

/// Puts a switch plan in the order that frees cards first: stops, restarts, starts.
/// @param actions - (service id, action) pairs
fn ordered_profile_plan(mut actions: Vec<(String, String)>) -> Vec<(String, String)> {
    actions.sort_by_key(|(_, action)| match action.as_str() { "stop" => 0, "restart" => 1, _ => 2 });
    actions
}

/// How long an unfinished switch claim is honoured before it is treated as abandoned.
const STALE_SWITCH_AFTER: chrono::TimeDelta = chrono::TimeDelta::minutes(15);

/// Reports whether an unfinished switch claim is old enough to have been abandoned.
fn switch_claim_is_stale(status: &ProfileSwitchStatus) -> bool {
    chrono::DateTime::parse_from_rfc3339(&status.started_at)
        .map(|started| chrono::Utc::now().signed_duration_since(started.with_timezone(&chrono::Utc)) > STALE_SWITCH_AFTER)
        .unwrap_or(true)
}

/// Formats the current instant the same way the rest of the API renders timestamps.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Describes the plan a switch is about to apply, in the shape the response has always used.
///
/// The switch now returns before any of it has run, so these carry `pending` rather than a result;
/// the finished outcomes are read from the switch status endpoint.
/// @param actions - the (service id, action) plan computed at switch time
fn planned_service_results(actions: &[(String, String)], database: &Database) -> Vec<serde_json::Value> {
    actions.iter().map(|(service_id, action)| {
        let name = database.get_service(service_id).ok().flatten().map(|service| service.name).unwrap_or_else(|| service_id.clone());
        serde_json::json!({"id":service_id,"name":name,"action":action,"status":"pending"})
    }).collect()
}

/// Chooses the process that shows a service without a port is running.
///
/// A service that was asked to stop is never adopted back (task-3767).
/// @param wanted - whether the service is meant to run
/// @param wrapper - its wrapper process, if there is one
fn no_port_process(wanted: bool, wrapper: Option<u32>) -> Option<u32> {
    wrapper.filter(|_| wanted)
}

/// Whether an automatic restart of a service without a port has to wait.
///
/// One that ends at once at every start is tried again every 30 minutes. Its last start is the last
/// time its log was written.
/// @param log_age - how long ago its log was written, when it has one
fn no_port_restart_waits(service: &ServiceRow, log_age: Option<Duration>) -> bool {
    service.port.is_none() && log_age.is_some_and(|age| age <= NO_PORT_RETRY)
}

/// Selects boot retry candidates from active-profile intent and the latest runtime state.
fn boot_retry_candidates(services: &[ServiceRow], profile: &ProfileView, running: &HashSet<String>) -> Vec<String> {
    let boot_ids = profile.services.iter().filter(|entry| entry.start_on_boot).map(|entry| entry.service_id.as_str()).collect::<HashSet<_>>();
    services.iter().filter(|service| boot_ids.contains(service.id.as_str()) && service.desired_status == "running" && !running.contains(&service.id)).map(|service| service.id.clone()).collect()
}

/// Chooses the authoritative listener for a service while ignoring WSL's Windows proxy PID.
///
/// A WSL service only ever adopts from the WSL map: the Windows-side proxy stays on the forwarded
/// port after the WSL process has stopped, so using it as the health signal is a permanent false
/// positive. A Windows service skips a proxy PID too and falls through to a real WSL listener,
/// which is the case a service that quietly moved into WSL produces.
fn listener_candidate(service: &ServiceRow, port: u16, snapshot: &ListenerSnapshot, table: &ProcessTable) -> Option<(ProcessKind, u32)> {
    let wsl_candidate = || snapshot.wsl.as_ref().and_then(|map| map.get(&port)).and_then(|pids| pids.first()).copied().map(|pid| (ProcessKind::WslAdopted, pid));
    if service.wsl { return wsl_candidate(); }
    snapshot.windows.as_ref()
        .and_then(|map| map.get(&port))
        .and_then(|pids| pids.iter().find(|pid| !is_wsl_proxy_pid(**pid, table)))
        .copied()
        .map(|pid| (ProcessKind::WindowsAdopted, pid))
        .or_else(wsl_candidate)
}

/// Warns loudly when the dashboard build the manager serves is missing.
///
/// The manager answers every UI request with a 503 when `.next` holds no production build, which is
/// invisible unless somebody opens the page: the desktop app shows the same plain-text line. Saying
/// it once at startup, naming the file and the command, turns a silent dead dashboard into
/// something the operator sees the moment the manager comes up.
impl AppState {
    fn warn_when_dashboard_build_is_missing(&self) {
        let index = self.config.repository_root.join(".next").join("server").join("app").join("index.html");
        if index.exists() { return; }
        tracing::error!(expected = %index.display(), "Service Manager dashboard build is MISSING - every UI request will answer 503. Run `npm run build:ui` in the repository root.");
    }
}

/// Returns whether the relevant OS listener snapshot succeeded for a service.
fn snapshot_available(service: &ServiceRow, snapshot: &ListenerSnapshot) -> bool {
    if service.wsl { snapshot.wsl.is_some() } else { snapshot.windows.is_some() || snapshot.wsl.is_some() }
}

/// Requires a specific, multi-word reason of at least ten characters.
pub fn validate_reason(reason: &str, action: &str) -> AppResult<()> {
    let trimmed = reason.trim();
    if trimmed.len() < 10 || trimmed.split_whitespace().count() < 2 { return Err(AppError::BadRequest(format!("A reason of at least 10 characters and more than one word is required to {action}."))); }
    Ok(())
}

/// Validates an optional TCP port.
fn validate_port(port: Option<i64>) -> AppResult<()> {
    if port.is_some_and(|port| !(1..=65535).contains(&port)) { return Err(AppError::BadRequest("Port must be an integer between 1 and 65535".into())); }
    Ok(())
}

/// Rejects a registration that contradicts a hard-coded command GPU pin.
fn validate_cuda_registration(registered: Option<&str>, command: &str) -> AppResult<()> {
    let Some(registered) = registered.map(str::trim).filter(|value| !value.is_empty()) else { return Ok(()) };
    if parse_cuda_devices(registered).is_empty() { return Err(AppError::BadRequest(format!("cudaDevice must be a GPU index or comma-separated mask, got \"{registered}\""))); }
    if let Some(command_pin) = command_cuda_device(command).filter(|pin| parse_cuda_devices(registered) != parse_cuda_devices(pin)) {
        return Err(AppError::Conflict(format!("Cannot set cudaDevice to \"{registered}\": the start command hard-codes GPU \"{command_pin}\".")));
    }
    Ok(())
}

/// Converts a revision snapshot into the normal partial-update structure.
fn mutation_from_snapshot(snapshot: &ConfigSnapshot) -> ServiceMutation {
    ServiceMutation { name: Some(snapshot.name.clone()), description: Some(snapshot.description.clone()), command: Some(snapshot.command.clone()), port: Some(snapshot.port), no_port: Some(snapshot.no_port), wsl: Some(snapshot.wsl), cuda_device: Some(snapshot.cuda_device.clone()), min_free_vram_mb: Some(snapshot.min_free_vram_mb), gpu_unload_url: Some(snapshot.gpu_unload_url.clone()), start_on_boot: Some(snapshot.start_on_boot), auto_restart: Some(snapshot.auto_restart), reason: None, author: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ProfileServiceSummary, ProfileServiceView};

    /// Builds a minimal service record for pure domain-selection tests.
    fn fixture_service(id: &str, desired_status: &str, wsl: bool) -> ServiceRow {
        ServiceRow { id: id.into(), name: id.into(), description: None, command: "fixture.exe".into(), port: Some(45000), no_port: false, wsl, cuda_device: None, min_free_vram_mb: None, start_on_boot: false, pid: None, status: "stopped".into(), desired_status: desired_status.into(), created_at: "2026-01-01T00:00:00.000Z".into(), updated_at: "2026-01-01T00:00:00.000Z".into(), gpu_unload_url: None }
    }

    /// Builds one active profile whose specified services are boot-managed.
    fn fixture_profile(service_ids: &[&str]) -> ProfileView {
        let services = service_ids.iter().enumerate().map(|(index, id)| ProfileServiceView { id: format!("override-{index}"), profile_id: "balanced".into(), service_id: (*id).into(), cuda_device: None, start_on_boot: true, auto_restart: false, service: ProfileServiceSummary { name: (*id).into(), port: Some(45000 + index as i64) } }).collect();
        ProfileView { id: "balanced".into(), name: "Balanced".into(), is_active: true, created_at: "2026-01-01T00:00:00.000Z".into(), updated_at: "2026-01-01T00:00:00.000Z".into(), services }
    }

    /// Builds one service's settings in a profile.
    fn fixture_entry(card: Option<&str>, start_on_boot: bool) -> ProfileServiceView {
        ProfileServiceView { id: "entry".into(), profile_id: "profile".into(), service_id: "service".into(), cuda_device: card.map(Into::into), start_on_boot, auto_restart: false, service: ProfileServiceSummary { name: "service".into(), port: None } }
    }

    /// A service that starts only on request and stays on its card is never started, stopped or restarted by a switch (task-3945).
    #[test]
    fn a_switch_leaves_a_service_that_starts_on_request_alone() {
        let entry = fixture_entry(Some("0"), false);
        for running in [false, true] { assert_eq!(profile_action(running, Some(&entry), Some(&entry)), None); }
    }

    /// A switch moves a running service whose card differs, also when no profile starts it at boot.
    #[test]
    fn a_switch_restarts_a_running_service_whose_card_changes() {
        let on = |card, boot| fixture_entry(Some(card), boot);
        assert_eq!(profile_action(true, Some(&on("1", false)), Some(&on("0", false))), Some("restart"));
        assert_eq!(profile_action(false, Some(&on("1", false)), Some(&on("0", false))), None);
        assert_eq!(profile_action(true, Some(&on("1", false)), Some(&on("1", false))), None);
        assert_eq!(profile_action(true, Some(&on("1", false)), Some(&fixture_entry(None, false))), None);
        assert_eq!(profile_action(true, Some(&on("1", false)), None), None);
        assert_eq!(profile_action(true, Some(&on("1", true)), Some(&on("0", false))), Some("stop"));
        assert_eq!(profile_action(true, Some(&on("1", true)), Some(&on("0", true))), Some("restart"));
        assert_eq!(profile_action(false, None, Some(&on("0", true))), Some("start"));
    }

    /// Gaming to Balanced: the small model stops, speech leaves the card, then the large model starts.
    #[test]
    fn a_switch_frees_cards_before_it_starts_anything() {
        let plan = [("large model", "start"), ("speech", "restart"), ("small model", "stop"), ("whisper", "start")].map(|(id, action)| (id.to_owned(), action.to_owned())).to_vec();
        let order = ordered_profile_plan(plan).into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(order, ["small model", "speech", "large model", "whisper"]);
    }

    /// Reasons must carry enough incident context to remain useful later.
    #[test]
    fn reason_validation_rejects_short_or_single_word_text() {
        assert!(validate_reason("fix", "update service").is_err());
        assert!(validate_reason("longsingleword", "update service").is_err());
        assert!(validate_reason("Move service to isolated port", "update service").is_ok());
    }

    /// Port validation enforces the full TCP range.
    #[test]
    fn port_validation_enforces_range() {
        assert!(validate_port(Some(0)).is_err());
        assert!(validate_port(Some(65536)).is_err());
        assert!(validate_port(Some(4000)).is_ok());
    }

    /// Boot retries exclude deliberate stops, already-running entries, and non-boot services.
    #[test]
    fn boot_retry_candidates_respect_intent() {
        let services = vec![fixture_service("retry", "running", false), fixture_service("stopped", "stopped", false), fixture_service("up", "running", false), fixture_service("unmanaged", "running", false)];
        let profile = fixture_profile(&["retry", "stopped", "up"]);
        let running = HashSet::from(["up".to_owned()]);
        assert_eq!(boot_retry_candidates(&services, &profile, &running), vec!["retry"]);
    }

    /// A service without a port runs while its wrapper runs, and a deliberate stop is respected.
    #[test]
    fn a_service_without_a_port_is_judged_by_its_wrapper() {
        let mut table = ProcessTable::default();
        for (pid, name, command) in [(7, "cmd.exe", "\"cmd.exe\" /d /s /c C:\\Temp\\service-abc.bat"), (8, "cmd.exe", "cmd /c call C:\\Temp\\service-def-cmd.bat"), (9, "pwsh.exe", "pwsh -c type service-ghi.bat")] {
            table.name_by_pid.insert(pid, name.into());
            table.command_by_pid.insert(pid, command.into());
        }
        assert_eq!(["abc", "def", "ghi"].map(|id| wrapper_process(id, &table)), [Some(7), None, None]);
        assert_eq!(no_port_process(true, Some(7)), Some(7));
        assert_eq!(no_port_process(false, Some(7)), None);
        assert_eq!(no_port_process(true, None), None);
    }

    /// A service without a port that ends at every start is not started again every few seconds.
    #[test]
    fn a_failing_service_without_a_port_is_retried_slowly() {
        let service = ServiceRow { port: None, ..fixture_service("site", "running", false) };
        assert!(no_port_restart_waits(&service, Some(Duration::from_secs(60))));
        assert!(!no_port_restart_waits(&service, Some(Duration::from_secs(31 * 60))));
        assert!(!no_port_restart_waits(&service, None));
        assert!(!no_port_restart_waits(&fixture_service("web", "running", false), Some(Duration::from_secs(60))));
    }

    /// Windows services prefer a Windows listener and fall back to a real WSL listener.
    #[test]
    fn listener_selection_prefers_windows_for_windows_services() {
        let snapshot = ListenerSnapshot { windows: Some(HashMap::from([(45000, vec![10])])), wsl: Some(HashMap::from([(45000, vec![20])])) };
        assert_eq!(listener_candidate(&fixture_service("windows", "running", false), 45000, &snapshot, &ProcessTable::default()), Some((ProcessKind::WindowsAdopted, 10)));
    }

    /// A Windows service never adopts WSL's forwarding proxy; it falls through to the real listener.
    #[test]
    fn listener_selection_skips_the_wsl_forwarding_proxy() {
        let snapshot = ListenerSnapshot { windows: Some(HashMap::from([(45000, vec![10])])), wsl: Some(HashMap::from([(45000, vec![20])])) };
        let table = ProcessTable { parent_by_pid: HashMap::new(), name_by_pid: HashMap::from([(10, "svchost.exe".into())]), command_by_pid: HashMap::new() };
        assert_eq!(listener_candidate(&fixture_service("windows", "running", false), 45000, &snapshot, &table), Some((ProcessKind::WslAdopted, 20)));
    }

    /// WSL services never adopt the Windows proxy PID for their forwarded port.
    #[test]
    fn listener_selection_uses_wsl_pid_for_wsl_services() {
        let snapshot = ListenerSnapshot { windows: Some(HashMap::from([(45000, vec![10])])), wsl: Some(HashMap::from([(45000, vec![20])])) };
        assert_eq!(listener_candidate(&fixture_service("wsl", "running", true), 45000, &snapshot, &ProcessTable::default()), Some((ProcessKind::WslAdopted, 20)));
    }

    /// A failed relevant snapshot remains unknown instead of proving a service stopped.
    #[test]
    fn snapshot_availability_is_service_specific() {
        let windows_only = ListenerSnapshot { windows: Some(HashMap::new()), wsl: None };
        assert!(snapshot_available(&fixture_service("windows", "running", false), &windows_only));
        assert!(!snapshot_available(&fixture_service("wsl", "running", true), &windows_only));
    }
}
