use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use notify::{
    Config as NotifyConfig, Event, EventKind, PathsMut, PollWatcher, RecommendedWatcher,
    RecursiveMode, Watcher,
    event::{ModifyKind, RemoveKind, RenameMode},
};
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    HostError,
    api::{
        RootSpec, TaskControl, WatchRequest, WorkspaceChange, WorkspaceChangeBatch,
        WorkspaceWatchSessionPort, WorkspaceWatcherFactoryPort,
    },
    change_set::ChangeSet,
};

const DEFAULT_RAW_EVENT_CAPACITY: usize = 4_096;
const DEFAULT_BATCH_CAPACITY: usize = 16;

#[derive(Clone, Debug)]
pub struct NativeWatcherConfig {
    pub debounce: Duration,
    pub max_wait: Duration,
    pub reconcile_interval: Option<Duration>,
    pub resume_check_interval: Option<Duration>,
    pub resume_threshold: Duration,
    pub max_changed_paths: usize,
    pub raw_event_capacity: usize,
    pub batch_capacity: usize,
    /// Uses notify's polling backend when set; `None` selects the native backend.
    pub poll_interval: Option<Duration>,
}

impl Default for NativeWatcherConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(750),
            max_wait: Duration::from_secs(5),
            reconcile_interval: Some(Duration::from_hours(1)),
            resume_check_interval: Some(Duration::from_secs(30)),
            resume_threshold: Duration::from_secs(90),
            max_changed_paths: 1_000,
            raw_event_capacity: DEFAULT_RAW_EVENT_CAPACITY,
            batch_capacity: DEFAULT_BATCH_CAPACITY,
            poll_interval: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NativeWatcherFactory {
    config: NativeWatcherConfig,
}

impl NativeWatcherFactory {
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: NativeWatcherConfig::default(),
        }
    }

    #[must_use]
    pub fn with_config(mut self, config: NativeWatcherConfig) -> Self {
        self.config = config;
        self
    }
}

impl Default for NativeWatcherFactory {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl WorkspaceWatcherFactoryPort for NativeWatcherFactory {
    async fn watch(
        &self,
        request: &WatchRequest,
        control: &TaskControl,
    ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
        check_control(control)?;
        let root = request.root.clone();
        if !root.path.is_absolute() {
            return Err(HostError::invalid_argument(format!(
                "watch root must be absolute: {}",
                root.path.display()
            )));
        }
        let metadata = fs::metadata(&root.path).map_err(|error| {
            HostError::invalid_argument(format!(
                "watch root {} could not be inspected: {error}",
                root.path.display()
            ))
        })?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(HostError::invalid_argument(format!(
                "watch root {} must be a file or directory",
                root.path.display()
            )));
        }

        let config = normalize_config(self.config.clone());
        let (raw_sender, raw_receiver) = mpsc::channel(config.raw_event_capacity);
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflow_notify = Arc::new(Notify::new());
        let watcher_root = root.clone();
        let watcher_sender = raw_sender.clone();
        let watcher_overflow = Arc::clone(&overflowed);
        let watcher_notify = Arc::clone(&overflow_notify);
        let root_is_file = metadata.is_file();
        let poll_interval = config.poll_interval;
        let initialization = tokio::task::spawn_blocking(move || {
            create_watcher(
                &watcher_root,
                root_is_file,
                &watcher_sender,
                &watcher_overflow,
                &watcher_notify,
                poll_interval,
            )
        });
        let (watcher, registration_error) = tokio::select! {
            () = control.cancellation.cancelled() => return Err(HostError::cancelled("watcher initialization was cancelled")),
            () = deadline_wait(control.deadline) => return Err(HostError::deadline_exceeded("watcher initialization exceeded its deadline")),
            result = initialization => match result.map_err(watcher_error)? {
                Ok(watcher) => (Some(watcher), None),
                Err(error) => {
                    warn!(%error, "native watcher initialization failed; retrying in background");
                    (None, Some(error.to_string()))
                }
            },
        };
        let (batch_sender, batch_receiver) = mpsc::channel(config.batch_capacity);
        let close = CancellationToken::new();
        let (flush_sender, flush_receiver) = mpsc::channel(1);
        let registration = Registration::new(registration_error);
        let registration_intact = Arc::clone(&registration.intact);
        let task = tokio::spawn(watch_loop(WatchLoop {
            flush_receiver,
            root,
            root_is_file: metadata.is_file(),
            config,
            watcher,
            registration,
            raw_sender,
            raw_receiver,
            overflowed,
            overflow_notify,
            batch_sender,
            close: close.clone(),
        }));
        Ok(Arc::new(NativeWatchSession {
            registration_intact,
            receiver: Mutex::new(batch_receiver),
            flush_sender,
            close,
            task: StdMutex::new(Some(task)),
        }))
    }
}

#[derive(Debug)]
struct NativeWatchSession {
    registration_intact: Arc<AtomicBool>,
    flush_sender: mpsc::Sender<FlushRequest>,
    receiver: Mutex<mpsc::Receiver<WorkspaceChangeBatch>>,
    close: CancellationToken,
    task: StdMutex<Option<JoinHandle<()>>>,
}

#[derive(Debug)]
struct FlushRequest {
    reconcile: bool,
    acknowledge: oneshot::Sender<Result<(), HostError>>,
}

impl Drop for NativeWatchSession {
    fn drop(&mut self) {
        self.close.cancel();
        if let Ok(mut task) = self.task.lock()
            && let Some(task) = task.take()
        {
            task.abort();
        }
    }
}

impl NativeWatchSession {
    async fn flush_changes(&self, reconcile: bool) -> Result<(), HostError> {
        let (sender, receiver) = oneshot::channel();
        self.flush_sender
            .send(FlushRequest {
                reconcile,
                acknowledge: sender,
            })
            .await
            .map_err(|_| HostError::resource_closed("workspace watcher has stopped"))?;
        receiver
            .await
            .map_err(|_| HostError::resource_closed("workspace watcher flush was interrupted"))?
    }
}

#[async_trait]
impl WorkspaceWatchSessionPort for NativeWatchSession {
    fn registration_intact(&self) -> bool {
        self.registration_intact.load(Ordering::Acquire)
    }

    async fn flush(&self) -> Result<(), HostError> {
        self.flush_changes(true).await
    }

    async fn flush_pending(&self) -> Result<(), HostError> {
        self.flush_changes(false).await
    }

    async fn next_changes(&self, control: &TaskControl) -> Result<WorkspaceChangeBatch, HostError> {
        check_control(control)?;
        if self.close.is_cancelled() {
            return Err(HostError::resource_closed(
                "workspace watch session has been closed",
            ));
        }
        let mut receiver = self.receiver.lock().await;
        tokio::select! {
            () = self.close.cancelled() => Err(HostError::resource_closed(
                "workspace watch session has been closed",
            )),
            () = control.cancellation.cancelled() => Err(HostError::cancelled(
                "waiting for workspace changes was cancelled",
            )),
            () = deadline_wait(control.deadline) => Err(HostError::deadline_exceeded(
                "waiting for workspace changes exceeded its deadline",
            )),
            batch = receiver.recv() => batch.ok_or_else(|| HostError::resource_closed(
                "workspace watch session is no longer available",
            )),
        }
    }

    async fn close(&self) -> Result<(), HostError> {
        self.close.cancel();
        let task = lock_task(&self.task).take();
        if let Some(task) = task {
            task.await.map_err(|error| {
                HostError::internal(format!("native watcher task failed: {error}"))
            })?;
        }
        Ok(())
    }
}

struct Registration {
    error: Option<String>,
    // Recovery can clear the current error. A gap still invalidates this session's proof.
    intact: Arc<AtomicBool>,
}

impl Registration {
    fn new(error: Option<String>) -> Self {
        Self {
            intact: Arc::new(AtomicBool::new(error.is_none())),
            error,
        }
    }

    fn failed(&mut self, error: &impl std::fmt::Display) {
        self.intact.store(false, Ordering::Release);
        self.error = Some(error.to_string());
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.intact.store(false, Ordering::Release);
    }
}

struct WatchLoop {
    flush_receiver: mpsc::Receiver<FlushRequest>,
    root: RootSpec,
    root_is_file: bool,
    config: NativeWatcherConfig,
    watcher: Option<NativeWatcher>,
    registration: Registration,
    raw_sender: mpsc::Sender<notify::Result<Event>>,
    raw_receiver: mpsc::Receiver<notify::Result<Event>>,
    overflowed: Arc<AtomicBool>,
    overflow_notify: Arc<Notify>,
    batch_sender: mpsc::Sender<WorkspaceChangeBatch>,
    close: CancellationToken,
}

#[allow(clippy::too_many_lines)]
async fn watch_loop(mut state: WatchLoop) {
    let mut changes = ChangeSet::new(state.config.max_changed_paths);
    let mut debounce_deadline = None;
    let mut max_wait_deadline = None;
    let mut reconcile_deadline = state
        .config
        .reconcile_interval
        .map(|interval| Instant::now() + interval);
    let mut resume_deadline = state
        .config
        .resume_check_interval
        .map(|interval| Instant::now() + interval);
    let mut last_resume_check = Instant::now();
    let mut alias_deadline = state
        .config
        .poll_interval
        .map(|interval| Instant::now() + interval);
    let initialization_failed = state.watcher.is_none();
    let mut retry_deadline = initialization_failed.then(|| Instant::now() + retry_delay(1));
    let mut stable_deadline =
        (!initialization_failed).then(|| Instant::now() + Duration::from_secs(1));
    let mut consecutive_errors = u32::from(initialization_failed);
    let mut recovery_reconcile_pending = initialization_failed;
    let mut pending_flush: Option<oneshot::Sender<Result<(), HostError>>> = None;
    if initialization_failed {
        changes.require_full_rescan();
        schedule_flush(
            &state.config,
            &mut debounce_deadline,
            &mut max_wait_deadline,
        );
    }

    loop {
        // Drain delivered raw events before acknowledging a reader's barrier.
        // Events not delivered by the OS are covered by recovery/periodic rescans.
        if pending_flush.is_some() && state.raw_receiver.is_empty() {
            if state.overflowed.swap(false, Ordering::AcqRel)
                || state.watcher.is_none()
                || retry_deadline.is_some()
            {
                changes.require_full_rescan();
                match refresh_watcher(&mut state).await {
                    Ok(()) if state.watcher.is_some() && consecutive_errors > 0 => {
                        retry_deadline = None;
                        stable_deadline = Some(Instant::now() + Duration::from_secs(1));
                    }
                    Ok(()) => {}
                    Err(error) => {
                        warn!(%error, "could not refresh watcher registrations at reader barrier");
                        state.registration.failed(&error);
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        stable_deadline = None;
                        retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                        recovery_reconcile_pending = true;
                    }
                }
            }
            if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                break;
            }
            debounce_deadline = None;
            max_wait_deadline = None;
            if let Some(acknowledge) = pending_flush.take() {
                let result = state
                    .registration
                    .error
                    .as_ref()
                    .map_or(Ok(()), |error| Err(watcher_error(error)));
                let _ = acknowledge.send(result);
            }
        }
        let mut refresh_registration = false;
        tokio::select! {
            () = state.close.cancelled() => break,
            () = sleep_until_option(alias_deadline) => {
                alias_deadline = state.config.poll_interval.map(|interval| Instant::now() + interval);
                if retry_deadline.is_none()
                    && let Some(watcher) = &state.watcher {
                    let aliases = watcher.aliases.clone();
                    let paths = tokio::task::spawn_blocking(move || aliases.changed_paths()).await;
                    if let Ok(paths) = paths
                        && !paths.is_empty() {
                        // notify polls symlink mtimes at second precision. Resolve admitted
                        // aliases explicitly so retargeting cannot leave their old watches live.
                        // Route changes through normal policy/control-file handling.
                        let mut event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)));
                        event.paths = paths;
                        if state.raw_sender.try_send(Ok(event)).is_err() {
                            state.overflowed.store(true, Ordering::Release);
                            state.overflow_notify.notify_one();
                        }
                        changes.require_full_rescan();
                        schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                    }
                }
            }
            Some(request) = state.flush_receiver.recv(), if pending_flush.is_none() => {
                pending_flush = Some(request.acknowledge);
                if !request.reconcile {
                    continue;
                }
                // Reconciliation covers native events still pending delivery or normalization.
                refresh_registration = true;
                changes.require_full_rescan();
            }
            () = sleep_until_option(debounce_deadline) => {
                if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                    break;
                }
                debounce_deadline = None;
                max_wait_deadline = None;
            }
            () = sleep_until_option(max_wait_deadline) => {
                if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                    break;
                }
                debounce_deadline = None;
                max_wait_deadline = None;
            }
            () = sleep_until_option(reconcile_deadline) => {
                refresh_registration = true;
                changes.require_full_rescan();
                schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                reconcile_deadline = state.config.reconcile_interval.map(|interval| Instant::now() + interval);
            }
            () = sleep_until_option(resume_deadline) => {
                let now = Instant::now();
                if now.duration_since(last_resume_check) > state.config.resume_threshold {
                    refresh_registration = true;
                    changes.require_full_rescan();
                    schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                }
                last_resume_check = now;
                resume_deadline = state.config.resume_check_interval.map(|interval| now + interval);
            }
            () = sleep_until_option(stable_deadline) => {
                consecutive_errors = 0;
                recovery_reconcile_pending = false;
                stable_deadline = None;
            }
            () = sleep_until_option(retry_deadline) => {
                let root = state.root.clone();
                let root_is_file = state.root_is_file;
                let sender = state.raw_sender.clone();
                let overflowed = Arc::clone(&state.overflowed);
                let notify = Arc::clone(&state.overflow_notify);
                let interval = state.config.poll_interval;
                let recovered = tokio::task::spawn_blocking(move || create_watcher(
                    &root, root_is_file, &sender, &overflowed, &notify, interval,
                )).await.map_err(watcher_error).and_then(|result| result);
                match recovered {
                    Ok(watcher) => {
                        state.watcher = Some(watcher);
                        state.registration.error = None;
                        retry_deadline = None;
                        stable_deadline = Some(Instant::now() + Duration::from_secs(1));
                        // Reconcile changes missed between backend failure and recovery.
                        changes.require_full_rescan();
                        schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                    }
                    Err(error) => {
                        warn!(%error, "failed to recover native watcher");
                        state.registration.failed(&error);
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                    }
                }
            }
            () = state.overflow_notify.notified() => {
                if state.overflowed.swap(false, Ordering::AcqRel) {
                    refresh_registration = true;
                    changes.require_full_rescan();
                    schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                }
            }
            raw = state.raw_receiver.recv() => {
                let Some(raw) = raw else { break; };
                match raw {
                    Ok(event) => {
                        let root = state.root.clone();
                        let root_is_file = state.root_is_file;
                        let watcher = state.watcher.take();
                        let result = tokio::task::spawn_blocking(move || {
                            let mut watcher = watcher;
                            let result =
                                process_raw_event(&mut watcher, &root, root_is_file, &event);
                            (watcher, result)
                        })
                        .await;
                        match result {
                            Ok((watcher, Ok(event_changes))) => {
                                state.watcher = watcher;
                                for change in event_changes {
                                    changes.add(change);
                                }
                            }
                            Ok((watcher, Err(error))) => {
                                warn!(%error, "native watcher event policy failed");
                                state.registration.failed(&error);
                                state.watcher = watcher;
                                consecutive_errors = consecutive_errors.saturating_add(1);
                                stable_deadline = None;
                                retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                                if !recovery_reconcile_pending {
                                    recovery_reconcile_pending = true;
                                    changes.require_full_rescan();
                                }
                            }
                            Err(error) => {
                                warn!(%error, "native watcher event worker failed");
                                state.registration.failed(&error);
                                state.watcher.take();
                                consecutive_errors = consecutive_errors.saturating_add(1);
                                stable_deadline = None;
                                retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                                if !recovery_reconcile_pending {
                                    recovery_reconcile_pending = true;
                                    changes.require_full_rescan();
                                }
                            }
                        }
                        if !changes.is_empty() {
                            schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                        }
                    }
                    Err(error) => {
                        warn!(%error, "native watcher backend failed");
                        state.registration.failed(&error);
                        state.watcher.take();
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        stable_deadline = None;
                        retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                        if !recovery_reconcile_pending {
                            recovery_reconcile_pending = true;
                            changes.require_full_rescan();
                            schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                        }
                    }
                }
            }
        }
        if refresh_registration {
            match refresh_watcher(&mut state).await {
                Ok(()) if state.watcher.is_some() && consecutive_errors > 0 => {
                    retry_deadline = None;
                    stable_deadline = Some(Instant::now() + Duration::from_secs(1));
                }
                Ok(()) => {}
                Err(error) => {
                    warn!(%error, "could not reconcile watcher registrations");
                    state.registration.failed(&error);
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    stable_deadline = None;
                    retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                    if !recovery_reconcile_pending {
                        recovery_reconcile_pending = true;
                        changes.require_full_rescan();
                        schedule_flush(
                            &state.config,
                            &mut debounce_deadline,
                            &mut max_wait_deadline,
                        );
                    }
                }
            }
        }
    }
    state.watcher.take();
}

async fn refresh_watcher(state: &mut WatchLoop) -> Result<(), HostError> {
    let Some(mut watcher) = state.watcher.take() else {
        return Ok(());
    };
    let root = state.root.clone();
    let root_is_file = state.root_is_file;
    let (watcher, result) = tokio::task::spawn_blocking(move || {
        let result = root
            .policy
            .invalidate()
            .and_then(|()| watcher.refresh(&root, root_is_file, false).map(|_| ()));
        (watcher, result)
    })
    .await
    .map_err(watcher_error)?;
    state.watcher = Some(watcher);
    if result.is_ok() {
        state.registration.error = None;
    }
    result
}

fn create_watcher(
    root: &RootSpec,
    root_is_file: bool,
    raw_sender: &mpsc::Sender<notify::Result<Event>>,
    overflowed: &Arc<AtomicBool>,
    overflow_notify: &Arc<Notify>,
    poll_interval: Option<Duration>,
) -> Result<NativeWatcher, HostError> {
    root.policy.invalidate()?;
    let sender = raw_sender.clone();
    let overflowed = Arc::clone(overflowed);
    let overflow_notify = Arc::clone(overflow_notify);
    let prefilter =
        (cfg!(target_os = "macos") && poll_interval.is_none() && root.recursive && !root_is_file)
            .then(|| RecursivePrefilter::new(root));
    let callback_prefilter = prefilter.clone();
    let handler = move |event| {
        enqueue_event(
            event,
            &sender,
            &overflowed,
            &overflow_notify,
            callback_prefilter.as_ref(),
        );
    };
    let backend = if let Some(interval) = poll_interval {
        WatchBackend::Poll(
            PollWatcher::new(
                handler,
                NotifyConfig::default()
                    .with_poll_interval(interval)
                    .with_compare_contents(true)
                    // Selection and alias traversal belong to our watch plan. The
                    // polling backend otherwise follows even excluded child links.
                    .with_follow_symlinks(false),
            )
            .map_err(watcher_error)?,
        )
    } else {
        WatchBackend::Recommended(
            RecommendedWatcher::new(handler, NotifyConfig::default().with_follow_symlinks(false))
                .map_err(watcher_error)?,
        )
    };
    let mut watcher = NativeWatcher {
        backend,
        registrations: BTreeMap::new(),
        aliases: WatchAliases::default(),
        pruned_directories: BTreeSet::new(),
        included_directories: BTreeSet::new(),
        control_index: None,
        prefilter,
        #[cfg(test)]
        force_recursive_root: false,
    };
    watcher.refresh(root, root_is_file, false)?;
    Ok(watcher)
}

/// Pure-memory prefilter evaluated on the native callback thread without disk
/// I/O or policy locks. Refreshed whenever a recursive watch plan commits.
#[derive(Clone, Debug)]
struct RecursivePrefilter {
    snapshot: Arc<StdMutex<Arc<PrefilterSnapshot>>>,
}

#[derive(Clone, Debug, Default)]
struct ControlPathIndex {
    /// Maps each configured control path and its resolved physical path to the
    /// configured control path(s) that produced it.
    exact: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// Strict ancestors of every path in `exact`.
    strict_ancestors: BTreeSet<PathBuf>,
}

impl ControlPathIndex {
    fn from_controls(controls: Vec<PathBuf>) -> Self {
        let mut index = Self::default();
        for control in controls {
            let resolved = resolve_missing_path(&control).ok().flatten();
            index.insert_entry(&control, &control);
            if let Some(resolved) = resolved {
                index.insert_entry(&resolved, &control);
            }
        }
        index
    }

    fn insert_entry(&mut self, key: &Path, control: &Path) {
        let entry = self.exact.entry(key.to_path_buf()).or_default();
        if !entry.iter().any(|existing| existing == control) {
            entry.push(control.to_path_buf());
        }
        for ancestor in key.ancestors().skip(1) {
            self.strict_ancestors.insert(ancestor.to_path_buf());
        }
    }

    fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
struct PrefilterSnapshot {
    active: bool,
    root_path: PathBuf,
    canonical_root: PathBuf,
    max_depth: Option<usize>,
    pruned_directories: BTreeSet<PathBuf>,
    protected_exact_and_ancestors: BTreeSet<PathBuf>,
    raw_control_exact: BTreeSet<PathBuf>,
    raw_control_ancestors: BTreeSet<PathBuf>,
    directory_aliases: BTreeMap<PathBuf, PathBuf>,
    file_alias_targets: BTreeSet<PathBuf>,
}

impl PrefilterSnapshot {
    fn inactive(root: &RootSpec) -> Self {
        let canonical_root = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        Self {
            active: false,
            root_path: root.path.clone(),
            canonical_root,
            max_depth: root.max_depth,
            pruned_directories: BTreeSet::new(),
            protected_exact_and_ancestors: BTreeSet::new(),
            raw_control_exact: BTreeSet::new(),
            raw_control_ancestors: BTreeSet::new(),
            directory_aliases: BTreeMap::new(),
            file_alias_targets: BTreeSet::new(),
        }
    }

    fn from_plan(root: &RootSpec, plan: &WatchPlan, control_index: &ControlPathIndex) -> Self {
        let canonical_root = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        let mut snapshot = Self {
            active: true,
            root_path: root.path.clone(),
            canonical_root: canonical_root.clone(),
            max_depth: root.max_depth,
            pruned_directories: plan.pruned_directories.clone(),
            protected_exact_and_ancestors: BTreeSet::new(),
            raw_control_exact: control_index.exact.keys().cloned().collect(),
            raw_control_ancestors: control_index.strict_ancestors.clone(),
            directory_aliases: plan.aliases.directories.clone(),
            file_alias_targets: plan.aliases.files.keys().cloned().collect(),
        };
        for control in control_index.exact.keys() {
            snapshot.protect_path_and_ancestors(control);
        }
        for (target, aliases) in &plan.aliases.files {
            snapshot.protect_path_and_ancestors(target);
            for alias in aliases {
                snapshot.protect_path_and_ancestors(alias);
            }
        }
        for (target, alias) in &plan.aliases.directories {
            // Skip the root identity mapping so root-relative filtering remains active.
            if target == &canonical_root && alias == &root.path {
                continue;
            }
            snapshot.protect_path_and_ancestors(target);
            snapshot.protect_path_and_ancestors(alias);
        }
        snapshot
    }

    fn protect_path_and_ancestors(&mut self, raw_path: &Path) {
        let Some(logical) = self.translate_to_logical(raw_path) else {
            return;
        };
        let mut current = Some(logical.as_path());
        while let Some(path) = current {
            if path == self.root_path || !path.starts_with(&self.root_path) {
                break;
            }
            self.protected_exact_and_ancestors
                .insert(path.to_path_buf());
            current = path.parent();
        }
    }

    fn direct_logical_path(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(relative) = path.strip_prefix(&self.canonical_root) {
            return (!relative.as_os_str().is_empty()).then(|| self.root_path.join(relative));
        }
        if let Ok(relative) = path.strip_prefix(&self.root_path) {
            return (!relative.as_os_str().is_empty()).then(|| path.to_path_buf());
        }
        None
    }

    fn translate_to_logical(&self, raw_path: &Path) -> Option<PathBuf> {
        // Match the longest directory alias target prefix, mirroring
        // `WatchAliases::translated_events`, so excluded subtrees inside
        // followed external or internal directory symlinks are pruned too.
        if let Some((target, alias)) = self
            .directory_aliases
            .iter()
            .filter(|(target, _)| raw_path.starts_with(target))
            .max_by_key(|(target, _)| target.components().count())
        {
            let suffix = raw_path
                .strip_prefix(target)
                .expect("matched directory prefix");
            let translated = alias.join(suffix);
            let under_root = translated
                .strip_prefix(&self.root_path)
                .is_ok_and(|relative| !relative.as_os_str().is_empty());
            return under_root.then_some(translated);
        }
        self.direct_logical_path(raw_path)
    }

    fn should_drop(&self, event: &Event) -> bool {
        if !self.active
            || event.need_rescan()
            || matches!(event.kind, EventKind::Any | EventKind::Other)
            || event.paths.is_empty()
        {
            return false;
        }
        event.paths.iter().all(|raw_path| {
            // Preserve explicit control paths (including external ones inside
            // followed symlinked directories) and any alias targets/ancestors
            // before applying directory-alias translation and subtree pruning.
            if self.raw_control_exact.contains(raw_path)
                || self.raw_control_ancestors.contains(raw_path)
                || self
                    .file_alias_targets
                    .iter()
                    .any(|target| target == raw_path || target.starts_with(raw_path))
                || self.directory_aliases.keys().any(|target| {
                    target != &self.canonical_root
                        && (target == raw_path || target.starts_with(raw_path))
                })
            {
                return false;
            }
            let Some(logical) = self.translate_to_logical(raw_path) else {
                return false;
            };
            if self.protected_exact_and_ancestors.contains(&logical) {
                return false;
            }
            // Preserve direct nested repository markers inside a rejected directory
            // even if a custom policy did not pre-register them in control_paths.
            if logical.file_name().and_then(std::ffi::OsStr::to_str) == Some(".git")
                && logical
                    .parent()
                    .is_some_and(|parent| self.pruned_directories.contains(parent))
            {
                return false;
            }
            let Ok(relative) = logical.strip_prefix(&self.root_path) else {
                return false;
            };
            if self
                .max_depth
                .is_some_and(|maximum| relative.components().count() > maximum)
            {
                return true;
            }
            has_pruned_strict_ancestor(&self.root_path, &logical, &self.pruned_directories)
        })
    }
}

impl RecursivePrefilter {
    fn new(root: &RootSpec) -> Self {
        Self {
            snapshot: Arc::new(StdMutex::new(Arc::new(PrefilterSnapshot::inactive(root)))),
        }
    }

    fn update_from_plan(
        &self,
        root: &RootSpec,
        plan: &WatchPlan,
        control_index: &ControlPathIndex,
    ) {
        let next = Arc::new(PrefilterSnapshot::from_plan(root, plan, control_index));
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }

    fn add_pruned_directory(&self, directory: PathBuf) {
        let mut guard = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.active || guard.pruned_directories.contains(&directory) {
            return;
        }
        let mut updated = (**guard).clone();
        updated.pruned_directories.insert(directory);
        *guard = Arc::new(updated);
    }

    fn should_drop(&self, event: &Event) -> bool {
        let snapshot = Arc::clone(
            &self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        snapshot.should_drop(event)
    }
}

fn has_pruned_strict_ancestor(
    root_path: &Path,
    logical_path: &Path,
    pruned_directories: &BTreeSet<PathBuf>,
) -> bool {
    let mut current = logical_path.parent();
    while let Some(parent) = current {
        if parent == root_path || !parent.starts_with(root_path) {
            break;
        }
        if pruned_directories.contains(parent) {
            return true;
        }
        current = parent.parent();
    }
    false
}

fn enqueue_event(
    event: notify::Result<Event>,
    sender: &mpsc::Sender<notify::Result<Event>>,
    overflowed: &AtomicBool,
    overflow_notify: &Notify,
    prefilter: Option<&RecursivePrefilter>,
) {
    // Directory enumeration itself produces access events on Linux. Drop them
    // before they can overflow the queue and trigger another enumeration.
    if matches!(&event, Ok(event) if matches!(event.kind, EventKind::Access(_)) && !event.need_rescan())
    {
        return;
    }
    // Under a recursive root watch on macOS, drop interior events from
    // excluded or over-depth subtrees (such as .git, .zvec-grep, or build
    // outputs) before they can fill the bounded queue and trigger rescans.
    if let (Ok(raw_event), Some(filter)) = (&event, prefilter)
        && filter.should_drop(raw_event)
    {
        return;
    }
    if sender.try_send(event).is_err() {
        overflowed.store(true, Ordering::Release);
        overflow_notify.notify_one();
    }
}

fn watcher_error(error: impl std::fmt::Display) -> HostError {
    HostError::storage_failure("native-watcher", error.to_string())
}

struct NativeWatcher {
    backend: WatchBackend,
    registrations: BTreeMap<PathBuf, WatchRegistration>,
    aliases: WatchAliases,
    pruned_directories: BTreeSet<PathBuf>,
    included_directories: BTreeSet<PathBuf>,
    control_index: Option<ControlPathIndex>,
    prefilter: Option<RecursivePrefilter>,
    #[cfg(test)]
    force_recursive_root: bool,
}

#[derive(Clone, Default)]
struct WatchAliases {
    directories: BTreeMap<PathBuf, PathBuf>,
    files: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

impl WatchAliases {
    fn changed_paths(&self) -> Vec<PathBuf> {
        self.directories
            .iter()
            .chain(
                self.files
                    .iter()
                    .flat_map(|(target, aliases)| aliases.iter().map(move |alias| (target, alias))),
            )
            .filter(|(target, alias)| {
                resolve_watch_alias(alias).ok().flatten().as_ref() != Some(*target)
            })
            .map(|(_, alias)| alias.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn translated_events(&self, event: &Event) -> Vec<Event> {
        if event.paths.is_empty() {
            return vec![event.clone()];
        }
        event
            .paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let mut translated = event.clone();
                if matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                ) {
                    translated.kind = EventKind::Modify(ModifyKind::Name(if index == 0 {
                        RenameMode::From
                    } else {
                        RenameMode::To
                    }));
                }
                let mut paths = BTreeSet::new();
                let directory_alias = self
                    .directories
                    .iter()
                    .filter(|(target, _)| path.starts_with(target))
                    .max_by_key(|(target, _)| target.components().count());
                if let Some((target, alias)) = directory_alias {
                    paths.insert(
                        alias.join(path.strip_prefix(target).expect("matched directory prefix")),
                    );
                } else {
                    paths.insert(path.clone());
                }
                if let Some(aliases) = self.files.get(path) {
                    paths.extend(aliases.iter().cloned());
                }
                if is_topology_event(event.kind) {
                    // A missing target's ancestors are watched until its parent reappears.
                    for (target, aliases) in &self.files {
                        if target.starts_with(path) {
                            paths.extend(aliases.iter().cloned());
                        }
                    }
                    for (target, alias) in &self.directories {
                        if target.starts_with(path) {
                            paths.insert(alias.clone());
                        }
                    }
                }
                translated.paths = paths.into_iter().collect();
                translated
            })
            .collect()
    }
}

#[derive(Default)]
struct WatchPlan {
    directories: BTreeMap<PathBuf, RecursiveMode>,
    aliases: WatchAliases,
    pruned_directories: BTreeSet<PathBuf>,
    included_directories: BTreeSet<PathBuf>,
}

impl WatchPlan {
    fn add_directory(&mut self, path: PathBuf, mode: RecursiveMode) {
        self.directories
            .entry(path)
            .and_modify(|existing| {
                if mode == RecursiveMode::Recursive {
                    *existing = RecursiveMode::Recursive;
                }
            })
            .or_insert(mode);
    }

    fn insert_non_recursive(&mut self, path: PathBuf) -> bool {
        use std::collections::btree_map::Entry;
        match self.directories.entry(path) {
            Entry::Vacant(entry) => {
                entry.insert(RecursiveMode::NonRecursive);
                true
            }
            Entry::Occupied(_) => false,
        }
    }
}

/// Stable directory identity without retaining an extra OS file handle per watch.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
struct DirectoryIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct WatchRegistration {
    identity: DirectoryIdentity,
    mode: RecursiveMode,
}

impl DirectoryIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                created: metadata.created().ok(),
            }
        }
    }
}

enum WatchBackend {
    Recommended(RecommendedWatcher),
    Poll(PollWatcher),
    #[cfg(test)]
    Recording(tests::RecordingBackend),
}

impl WatchBackend {
    fn paths_mut(&mut self) -> Box<dyn PathsMut + '_> {
        match self {
            Self::Recommended(watcher) => watcher.paths_mut(),
            Self::Poll(watcher) => watcher.paths_mut(),
            #[cfg(test)]
            Self::Recording(watcher) => watcher.paths_mut(),
        }
    }
}

enum BatchTarget<'a> {
    Idle(&'a mut WatchBackend),
    Active(Box<dyn PathsMut + 'a>),
    Committed,
}

impl BatchTarget<'_> {
    fn paths_mut(&mut self) -> &mut dyn PathsMut {
        // `FsEventWatcher::paths_mut` stops the stream on creation, so defer
        // opening the batch until registrations actually change.
        match std::mem::replace(self, Self::Committed) {
            Self::Idle(backend) => *self = Self::Active(backend.paths_mut()),
            Self::Active(paths) => *self = Self::Active(paths),
            Self::Committed => unreachable!("watch batch already committed"),
        }
        match self {
            Self::Active(paths) => paths.as_mut(),
            Self::Idle(_) | Self::Committed => unreachable!("watch batch is active"),
        }
    }

    fn commit(mut self) -> Result<(), HostError> {
        if let Self::Active(paths) = std::mem::replace(&mut self, Self::Committed) {
            paths.commit().map_err(watcher_error)?;
        }
        Ok(())
    }
}

struct WatchBatch<'a> {
    target: BatchTarget<'a>,
    registrations: &'a mut BTreeMap<PathBuf, WatchRegistration>,
}

impl<'a> WatchBatch<'a> {
    fn new(
        backend: &'a mut WatchBackend,
        registrations: &'a mut BTreeMap<PathBuf, WatchRegistration>,
    ) -> Self {
        Self {
            target: BatchTarget::Idle(backend),
            registrations,
        }
    }

    fn register(&mut self, path: &Path, mode: RecursiveMode) -> Result<bool, HostError> {
        let Some(metadata) = watch_path_result(path, "inspect directory", fs::metadata(path))?
        else {
            return Ok(false);
        };
        let registration = WatchRegistration {
            identity: DirectoryIdentity::from_metadata(&metadata),
            mode,
        };
        if self.registrations.get(path) == Some(&registration) {
            return Ok(false);
        }
        if self.registrations.contains_key(path) {
            self.unregister(path);
        }
        match self.target.paths_mut().add(path, mode) {
            Ok(()) => {
                self.registrations.insert(path.to_path_buf(), registration);
                Ok(true)
            }
            Err(_)
                if fs::metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound) =>
            {
                Ok(false)
            }
            Err(error) => Err(watcher_error(format!(
                "could not watch {}: {error}",
                path.display()
            ))),
        }
    }

    fn unregister(&mut self, path: &Path) {
        // Removed directories can have already been dropped by the backend.
        let _ = self.target.paths_mut().remove(path);
        self.registrations.remove(path);
    }

    fn commit(self) -> Result<(), HostError> {
        self.target.commit()
    }
}

const MAX_FOLLOW_CONVERGENCE_PASSES: usize = 4;

impl NativeWatcher {
    const fn uses_recursive_root(&self, root: &RootSpec, root_is_file: bool) -> bool {
        // macOS FSEvents enforces a 4,096-path stream limit and restarts the
        // stream on each registration batch. Watching a recursive root directly
        // avoids registering per-subdirectory watches and relies on the
        // prefilter snapshot and `normalize_event_with_pruning` to prune
        // excluded subtrees.
        #[cfg(test)]
        if self.force_recursive_root && root.recursive && !root_is_file {
            return true;
        }
        cfg!(target_os = "macos")
            && matches!(self.backend, WatchBackend::Recommended(_))
            && root.recursive
            && !root_is_file
    }

    fn registered_path_changed(&self, event: &Event) -> bool {
        is_topology_event(event.kind)
            && event.paths.iter().any(|path| {
                self.registrations.contains_key(path)
                    || self
                        .aliases
                        .directories
                        .iter()
                        .any(|(target, alias)| target.starts_with(path) || alias.starts_with(path))
                    || self.aliases.files.iter().any(|(target, aliases)| {
                        target.starts_with(path)
                            || aliases.iter().any(|alias| alias.starts_with(path))
                    })
            })
    }

    fn refresh(
        &mut self,
        root: &RootSpec,
        root_is_file: bool,
        emit_alias_changes: bool,
    ) -> Result<Vec<WorkspaceChange>, HostError> {
        if self.uses_recursive_root(root, root_is_file) {
            return self.refresh_recursive(root, emit_alias_changes);
        }
        let mut batch = WatchBatch::new(&mut self.backend, &mut self.registrations);
        let desired = match watch_directories(root, root_is_file, &mut |path| {
            batch
                .register(path, RecursiveMode::NonRecursive)
                .map(|_| ())
        }) {
            Ok(plan) => plan,
            Err(error) => {
                // Ensure any opened `PathsMut` batch resumes the backend stream.
                let _ = batch.commit();
                return Err(error);
            }
        };
        unregister_stale(&mut batch, &desired.directories);
        batch.commit()?;
        let desired_control_index = ControlPathIndex::from_controls(root.policy.control_paths());
        let changes = if emit_alias_changes {
            alias_transition_changes(
                root,
                &self.aliases,
                &desired.aliases,
                &desired_control_index,
            )
        } else {
            Vec::new()
        };
        self.aliases = desired.aliases;
        self.control_index = Some(desired_control_index);
        Ok(changes)
    }

    fn refresh_recursive(
        &mut self,
        root: &RootSpec,
        emit_alias_changes: bool,
    ) -> Result<Vec<WorkspaceChange>, HostError> {
        let mut changes = Vec::new();
        let prefilter = self.prefilter.clone();
        for pass in 0..MAX_FOLLOW_CONVERGENCE_PASSES {
            if pass > 0 {
                // Reload cached ignore/marker rules before each verification
                // pass so rules edited before the new watch started take effect.
                root.policy.invalidate()?;
            }
            let mut batch = WatchBatch::new(&mut self.backend, &mut self.registrations);
            let mut added_watch = false;
            let desired = match recursive_watch_plan(root).and_then(|plan| {
                for (path, mode) in &plan.directories {
                    let registered = batch.register(path, *mode)?;
                    if registered {
                        added_watch = true;
                    }
                }
                Ok(plan)
            }) {
                Ok(plan) => plan,
                Err(error) => {
                    // Ensure any opened `PathsMut` batch resumes the backend stream.
                    let _ = batch.commit();
                    return Err(error);
                }
            };
            unregister_stale(&mut batch, &desired.directories);
            batch.commit()?;
            let re_included: Vec<PathBuf> = self
                .pruned_directories
                .intersection(&desired.included_directories)
                .cloned()
                .collect();
            let directory_aliases_changed = desired
                .aliases
                .directories
                .iter()
                .any(|(target, alias)| self.aliases.directories.get(target) != Some(alias));
            let desired_control_index =
                ControlPathIndex::from_controls(root.policy.control_paths());
            let file_aliases_changed = desired.aliases.files.iter().any(|(target, aliases)| {
                self.aliases
                    .files
                    .get(target)
                    .is_none_or(|existing| !aliases.is_subset(existing))
            });
            let control_deps_changed = desired_control_index.exact.keys().any(|path| {
                self.control_index
                    .as_ref()
                    .is_none_or(|existing| !existing.exact.contains_key(path))
            }) || file_aliases_changed;
            if emit_alias_changes || pass > 0 {
                changes.extend(alias_transition_changes(
                    root,
                    &self.aliases,
                    &desired.aliases,
                    &desired_control_index,
                ));
                // Rescan directories that transitioned from included to pruned
                // (e.g. dynamically became storage dirs) before the new prefilter
                // snapshot starts dropping their interior events.
                for dir in &desired.pruned_directories {
                    if self.included_directories.contains(dir)
                        && let Ok(relative) = dir.strip_prefix(&root.path)
                        && !relative.as_os_str().is_empty()
                    {
                        changes.push(WorkspaceChange::RescanDirectory(relative.to_path_buf()));
                    }
                }
                // Rescan directories that transitioned from pruned to included
                // so files created while the previous prefilter snapshot still
                // filtered them are not lost.
                for dir in &re_included {
                    if let Ok(relative) = dir.strip_prefix(&root.path)
                        && !relative.as_os_str().is_empty()
                    {
                        changes.push(WorkspaceChange::RescanDirectory(relative.to_path_buf()));
                    }
                }
            }
            if let Some(prefilter) = &prefilter {
                prefilter.update_from_plan(root, &desired, &desired_control_index);
            }
            self.pruned_directories = desired.pruned_directories;
            self.included_directories = desired.included_directories;
            self.aliases = desired.aliases;
            self.control_index = Some(desired_control_index);
            // Re-verify once after committing any change that expands watch
            // coverage or control dependencies: newly added or replaced watches,
            // re-included directories, newly added/changed directory aliases,
            // or newly discovered control paths and file-alias targets.
            let needs_reverify = added_watch
                || !re_included.is_empty()
                || directory_aliases_changed
                || control_deps_changed;
            if !needs_reverify {
                break;
            }
            if pass + 1 == MAX_FOLLOW_CONVERGENCE_PASSES {
                return Err(watcher_error(
                    "recursive watch registration did not converge after concurrent updates",
                ));
            }
        }
        Ok(changes)
    }
}

fn process_raw_event(
    watcher: &mut Option<NativeWatcher>,
    root: &RootSpec,
    root_is_file: bool,
    event: &Event,
) -> Result<Vec<WorkspaceChange>, HostError> {
    let uses_recursive_root = watcher
        .as_ref()
        .is_some_and(|watcher| watcher.uses_recursive_root(root, root_is_file));
    // Check raw paths against configured control files and their ancestors
    // before directory-alias translation replaces a physical control path with
    // a logical path inside an excluded subtree.
    let cached_controls = watcher
        .as_ref()
        .and_then(|watcher| watcher.control_index.as_ref());
    let mut combined = raw_control_policy_changes(root, event, cached_controls)?;
    let events = watcher.as_ref().map_or_else(
        || vec![event.clone()],
        |watcher| watcher.aliases.translated_events(event),
    );
    for translated in &events {
        let mut pruning = uses_recursive_root.then(|| {
            let watcher = watcher.as_mut().expect("recursive watcher");
            RecursivePruningState {
                pruned_directories: &mut watcher.pruned_directories,
                included_directories: &watcher.included_directories,
                prefilter: watcher.prefilter.as_ref(),
            }
        });
        let normalized =
            normalize_event_with_pruning(root, root_is_file, translated, pruning.as_mut())?;
        for change in normalized.changes {
            if !combined.changes.contains(&change) {
                combined.changes.push(change);
            }
        }
        combined.refresh_registration |= normalized.refresh_registration;
    }
    let registered_changed = watcher.as_ref().is_some_and(|watcher| {
        watcher.registered_path_changed(event)
            || events
                .iter()
                .any(|translated| watcher.registered_path_changed(translated))
    });
    if let Some(watcher) = watcher
        && (combined.refresh_registration || registered_changed)
    {
        root.policy.invalidate()?;
        let alias_changes = watcher.refresh(root, root_is_file, true)?;
        combined.changes.extend(alias_changes);
    }
    Ok(combined.changes)
}

fn raw_control_policy_changes(
    root: &RootSpec,
    event: &Event,
    cached_controls: Option<&ControlPathIndex>,
) -> Result<NormalizedEvent, HostError> {
    let mut combined = NormalizedEvent {
        changes: Vec::new(),
        refresh_registration: false,
    };
    let fallback;
    let control_index = if let Some(cached) = cached_controls {
        cached
    } else {
        let control_paths = root.policy.control_paths();
        if control_paths.is_empty() {
            return Ok(combined);
        }
        fallback = ControlPathIndex::from_controls(control_paths);
        &fallback
    };
    if control_index.is_empty() {
        return Ok(combined);
    }
    let topology_event = is_topology_event(event.kind);
    for raw_path in &event.paths {
        if topology_event && control_index.strict_ancestors.contains(raw_path) {
            root.policy.invalidate()?;
            if !combined.changes.contains(&WorkspaceChange::Rescan) {
                combined.changes.push(WorkspaceChange::Rescan);
            }
            combined.refresh_registration = true;
            continue;
        }
        if let Some(controls) = control_index.exact.get(raw_path) {
            let mut matched = false;
            if let Some(directory) = root.policy.control_file_changed(raw_path)? {
                let change = WorkspaceChange::RescanDirectory(directory);
                if !combined.changes.contains(&change) {
                    combined.changes.push(change);
                }
                combined.refresh_registration = true;
                matched = true;
            }
            if !matched {
                for control in controls {
                    if control != raw_path
                        && let Some(directory) = root.policy.control_file_changed(control)?
                    {
                        let change = WorkspaceChange::RescanDirectory(directory);
                        if !combined.changes.contains(&change) {
                            combined.changes.push(change);
                        }
                        combined.refresh_registration = true;
                    }
                }
            }
        }
    }
    Ok(combined)
}

fn unregister_stale(batch: &mut WatchBatch<'_>, desired: &BTreeMap<PathBuf, RecursiveMode>) {
    let stale: Vec<_> = batch
        .registrations
        .keys()
        .filter(|path| !desired.contains_key(*path))
        .cloned()
        .collect();
    for path in stale {
        batch.unregister(&path);
    }
}

fn alias_transition_changes(
    root: &RootSpec,
    previous: &WatchAliases,
    next: &WatchAliases,
    control_index: &ControlPathIndex,
) -> Vec<WorkspaceChange> {
    let mut changes = Vec::new();
    for (target, new_alias) in &next.directories {
        if new_alias == &root.path || previous.directories.get(target) == Some(new_alias) {
            continue;
        }
        if let Ok(relative) = new_alias.strip_prefix(&root.path)
            && !relative.as_os_str().is_empty()
        {
            changes.push(WorkspaceChange::RescanDirectory(relative.to_path_buf()));
        }
    }
    for (target, old_alias) in &previous.directories {
        if old_alias == &root.path || next.directories.get(target) == Some(old_alias) {
            continue;
        }
        if let Ok(relative) = old_alias.strip_prefix(&root.path)
            && !relative.as_os_str().is_empty()
        {
            changes.push(if old_alias.exists() {
                WorkspaceChange::RescanDirectory(relative.to_path_buf())
            } else {
                WorkspaceChange::DeletePrefix(relative.to_path_buf())
            });
        }
    }
    for (target, new_aliases) in &next.files {
        let old_aliases = previous.files.get(target);
        for alias in new_aliases {
            if old_aliases.is_some_and(|existing| existing.contains(alias)) {
                continue;
            }
            if let Ok(relative) = alias.strip_prefix(&root.path)
                && !relative.as_os_str().is_empty()
            {
                let target_is_file = fs::metadata(alias).is_ok_and(|metadata| metadata.is_file());
                if !target_is_file {
                    // Dangling aliases (such as a directory symlink whose target
                    // was deleted) stay in `aliases.files` only to watch for
                    // target recreation and must not emit an `Upsert`.
                    continue;
                }
                if root.policy.is_implicit_control_file(alias) {
                    changes.push(WorkspaceChange::RescanDirectory(
                        relative.parent().unwrap_or(Path::new("")).to_path_buf(),
                    ));
                } else if control_index.exact.contains_key(alias) {
                    changes.push(WorkspaceChange::RescanDirectory(PathBuf::new()));
                } else if root.policy.includes_file(alias).unwrap_or(false) {
                    changes.push(WorkspaceChange::Upsert(relative.to_path_buf()));
                }
            }
        }
    }
    changes
}

/// Build a recursive root watch plan that avoids registering per-subdirectory
/// watches while preserving root replacement, nested ignore controls, excluded
/// subtree snapshots, and followed symlink coverage.
fn recursive_watch_plan(root: &RootSpec) -> Result<WatchPlan, HostError> {
    let mut plan = WatchPlan::default();
    let mut non_recursive = BTreeSet::new();
    // Watching the parent preserves root replacement and recreation detection.
    add_existing_parent(&root.path, &mut non_recursive)?;
    for control_path in root.policy.control_paths() {
        non_recursive.extend(control_watch_directories(&control_path, &mut plan.aliases)?);
    }

    let mut recursive_canonical_roots = Vec::new();
    if root.policy.can_descend(&root.path)?
        && let Some(root_metadata) =
            watch_path_result(&root.path, "inspect directory", fs::metadata(&root.path))?
                .filter(fs::Metadata::is_dir)
        && let Some(canonical_root) = watch_path_result(
            &root.path,
            "resolve directory",
            fs::canonicalize(&root.path),
        )?
    {
        if canonical_root != root.path {
            plan.aliases
                .directories
                .insert(canonical_root.clone(), root.path.clone());
        }
        plan.add_directory(root.path.clone(), RecursiveMode::Recursive);
        plan.included_directories.insert(root.path.clone());
        recursive_canonical_roots.push(canonical_root.clone());

        #[cfg(not(unix))]
        let _ = root_metadata;
        let mut traversal = RecursiveTreeWalk {
            #[cfg(unix)]
            visited_ids: BTreeSet::from([DirectoryIdentity::from_metadata(&root_metadata)]),
            visited_canonical: BTreeSet::from([canonical_root]),
            recursive_roots: &mut recursive_canonical_roots,
            non_recursive: &mut non_recursive,
            plan: &mut plan,
        };
        collect_recursive_tree(root, &root.path, 0, &mut traversal)?;
    }

    // Inspecting directories or traversing followed links may discover nested
    // ignore-file symlinks or repository markers that require control watches.
    for control_path in root.policy.control_paths() {
        non_recursive.extend(control_watch_directories(&control_path, &mut plan.aliases)?);
    }
    for path in non_recursive {
        if !is_covered_by_recursive_roots(&path, &recursive_canonical_roots)? {
            plan.add_directory(path, RecursiveMode::NonRecursive);
        }
    }
    Ok(plan)
}

struct RecursiveTreeWalk<'a> {
    #[cfg(unix)]
    visited_ids: BTreeSet<DirectoryIdentity>,
    visited_canonical: BTreeSet<PathBuf>,
    recursive_roots: &'a mut Vec<PathBuf>,
    non_recursive: &'a mut BTreeSet<PathBuf>,
    plan: &'a mut WatchPlan,
}

fn is_covered_by_recursive_roots(
    path: &Path,
    recursive_roots: &[PathBuf],
) -> Result<bool, HostError> {
    if recursive_roots.is_empty() {
        return Ok(false);
    }
    let Some(canonical) = watch_path_result(path, "resolve directory", fs::canonicalize(path))?
    else {
        return Ok(false);
    };
    Ok(recursive_roots
        .iter()
        .any(|recursive_root| canonical.starts_with(recursive_root)))
}

fn collect_recursive_tree(
    root: &RootSpec,
    path: &Path,
    depth: usize,
    walk: &mut RecursiveTreeWalk<'_>,
) -> Result<(), HostError> {
    if root.max_depth.is_some_and(|maximum| depth + 1 > maximum) {
        return Ok(());
    }
    let descend = root.recursive && root.max_depth.is_none_or(|maximum| depth + 1 < maximum);
    let Some(entries) = watch_path_result(path, "read directory", fs::read_dir(path))? else {
        return Ok(());
    };
    let mut entries = entries.collect::<Result<Vec<_>, _>>().map_err(|error| {
        watcher_error(format!(
            "could not read directory entry {}: {error}",
            path.display()
        ))
    })?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let entry_path = entry.path();
        let Some(file_type) =
            watch_path_result(&entry_path, "inspect directory entry", entry.file_type())?
        else {
            continue;
        };
        if file_type.is_dir() && descend {
            if !root.policy.can_descend_child(&entry_path)? {
                walk.plan.pruned_directories.insert(entry_path);
                continue;
            }
            if !mark_directory_visited(&entry, &entry_path, root.follow, walk)? {
                continue;
            }
            walk.plan.included_directories.insert(entry_path.clone());
            collect_recursive_tree(root, &entry_path, depth + 1, walk)?;
        } else if file_type.is_symlink() {
            if root.follow {
                collect_recursive_follow_symlink(root, &entry_path, depth, descend, walk)?;
            }
            if root.policy.is_implicit_control_file(&entry_path)
                && !fs::metadata(&entry_path).is_ok_and(|metadata| metadata.is_dir())
            {
                // Discover nested ignore-file symlinks (including initially
                // missing targets) even when ordinary source links are
                // unfollowed or hidden files are excluded.
                walk.non_recursive.extend(control_watch_directories(
                    &entry_path,
                    &mut walk.plan.aliases,
                )?);
            }
        }
    }
    Ok(())
}

fn mark_directory_visited(
    entry: &fs::DirEntry,
    entry_path: &Path,
    follow: bool,
    walk: &mut RecursiveTreeWalk<'_>,
) -> Result<bool, HostError> {
    #[cfg(unix)]
    if !follow {
        let Some(metadata) = watch_path_result(entry_path, "inspect directory", entry.metadata())?
        else {
            return Ok(false);
        };
        return Ok(walk
            .visited_ids
            .insert(DirectoryIdentity::from_metadata(&metadata)));
    }
    #[cfg(not(unix))]
    let _ = (entry, follow);
    let Some(canonical) = watch_path_result(
        entry_path,
        "resolve directory",
        fs::canonicalize(entry_path),
    )?
    else {
        return Ok(false);
    };
    Ok(walk.visited_canonical.insert(canonical))
}

fn collect_recursive_follow_symlink(
    root: &RootSpec,
    entry_path: &Path,
    depth: usize,
    descend: bool,
    walk: &mut RecursiveTreeWalk<'_>,
) -> Result<(), HostError> {
    if !root.policy.includes_child_file(entry_path)?
        && !root.policy.can_descend_child(entry_path)?
    {
        return Ok(());
    }
    if watch_path_result(entry_path, "inspect link target", fs::metadata(entry_path))?
        .is_some_and(|metadata| metadata.is_dir())
    {
        if !descend || !root.policy.can_descend_child(entry_path)? {
            return Ok(());
        }
        let Some(canonical) = watch_path_result(
            entry_path,
            "resolve directory",
            fs::canonicalize(entry_path),
        )?
        else {
            return Ok(());
        };
        if !walk.visited_canonical.insert(canonical.clone()) {
            return Ok(());
        }
        if canonical != entry_path {
            walk.plan
                .aliases
                .directories
                .insert(canonical.clone(), entry_path.to_path_buf());
        }
        walk.plan
            .included_directories
            .insert(entry_path.to_path_buf());
        if !walk
            .recursive_roots
            .iter()
            .any(|existing| canonical.starts_with(existing))
        {
            walk.plan
                .add_directory(canonical.clone(), RecursiveMode::Recursive);
            walk.recursive_roots.push(canonical);
        }
        collect_recursive_tree(root, entry_path, depth + 1, walk)?;
    } else {
        add_file_link_parents(root, entry_path, walk.non_recursive, &mut walk.plan.aliases)?;
    }
    Ok(())
}

/// Discover only traversable directories before asking the OS to allocate watches.
fn watch_directories(
    root: &RootSpec,
    root_is_file: bool,
    register: &mut impl FnMut(&Path) -> Result<(), HostError>,
) -> Result<WatchPlan, HostError> {
    let mut plan = WatchPlan::default();
    let mut initial = BTreeSet::new();
    // Watching the parent preserves root replacement and recreation detection.
    add_existing_parent(&root.path, &mut initial)?;
    for control_path in root.policy.control_paths() {
        initial.extend(control_watch_directories(&control_path, &mut plan.aliases)?);
    }
    for path in initial {
        if plan.insert_non_recursive(path.clone()) {
            register(&path)?;
        }
    }
    if root_is_file {
        if watch_path_result(&root.path, "inspect root", fs::symlink_metadata(&root.path))?
            .is_some_and(|metadata| metadata.is_symlink())
        {
            add_file_link(root, &root.path, &mut plan, register)?;
        }
    } else {
        let mut visited = BTreeSet::new();
        collect_watch_directories(root, &root.path, 0, &mut visited, &mut plan, register)?;
    }
    // Traversal may discover additional rule files (including symlink targets).
    for control in root.policy.control_paths() {
        for parent in control_watch_directories(&control, &mut plan.aliases)? {
            if plan.insert_non_recursive(parent.clone()) {
                register(&parent)?;
            }
        }
    }
    Ok(plan)
}

fn control_watch_directories(
    control: &Path,
    aliases: &mut WatchAliases,
) -> Result<BTreeSet<PathBuf>, HostError> {
    let mut directories = BTreeSet::new();
    add_existing_parent(control, &mut directories)?;
    // Some controls (such as .git markers) only require observing the link's
    // existence. Their policy decides whether an unreadable target is an error.
    if let Some(target) = resolve_watch_alias(control).ok().flatten()
        && target != control
    {
        add_existing_parent(&target, &mut directories)?;
        aliases
            .files
            .entry(target)
            .or_default()
            .insert(control.to_path_buf());
    }
    Ok(directories)
}

fn add_existing_parent(path: &Path, directories: &mut BTreeSet<PathBuf>) -> Result<(), HostError> {
    let mut parent = path.parent();
    while let Some(path) = parent {
        if watch_path_result(path, "inspect parent directory", fs::metadata(path))?
            .is_some_and(|metadata| metadata.is_dir())
        {
            directories.insert(path.to_path_buf());
            break;
        }
        parent = path.parent();
    }
    Ok(())
}

fn collect_watch_directories(
    root: &RootSpec,
    path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    plan: &mut WatchPlan,
    register: &mut impl FnMut(&Path) -> Result<(), HostError>,
) -> Result<(), HostError> {
    if !root.policy.can_descend(path)? {
        return Ok(());
    }
    if !watch_path_result(path, "inspect directory", fs::metadata(path))?
        .is_some_and(|metadata| metadata.is_dir())
    {
        return Ok(());
    }
    let Some(canonical) = watch_path_result(path, "resolve directory", fs::canonicalize(path))?
    else {
        return Ok(());
    };
    if !visited.insert(canonical.clone()) {
        return Ok(());
    }
    if canonical != path {
        plan.aliases
            .directories
            .insert(canonical, path.to_path_buf());
    }
    // Register before enumerating children so concurrent directory creation is queued.
    if plan.insert_non_recursive(path.to_path_buf()) {
        register(path)?;
    }
    if root.max_depth.is_some_and(|maximum| depth + 1 > maximum) {
        return Ok(());
    }
    let descend = root.recursive && root.max_depth.is_none_or(|maximum| depth + 1 < maximum);
    let Some(entries) = watch_path_result(path, "read directory", fs::read_dir(path))? else {
        return Ok(());
    };
    let mut entries = entries.collect::<Result<Vec<_>, _>>().map_err(|error| {
        watcher_error(format!(
            "could not read directory entry {}: {error}",
            path.display()
        ))
    })?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let Some(file_type) =
            watch_path_result(&entry.path(), "inspect directory entry", entry.file_type())?
        else {
            continue;
        };
        if file_type.is_dir() && descend {
            collect_watch_directories(root, &entry.path(), depth + 1, visited, plan, register)?;
        } else if root.follow && file_type.is_symlink() {
            if !root.policy.includes_file(&entry.path())?
                && !root.policy.can_descend(&entry.path())?
            {
                continue;
            }
            if watch_path_result(
                &entry.path(),
                "inspect link target",
                fs::metadata(entry.path()),
            )?
            .is_some_and(|metadata| metadata.is_dir())
            {
                if descend {
                    collect_watch_directories(
                        root,
                        &entry.path(),
                        depth + 1,
                        visited,
                        plan,
                        register,
                    )?;
                }
            } else {
                add_file_link(root, &entry.path(), plan, register)?;
            }
        }
    }
    Ok(())
}

fn add_file_link(
    root: &RootSpec,
    alias: &Path,
    plan: &mut WatchPlan,
    register: &mut impl FnMut(&Path) -> Result<(), HostError>,
) -> Result<(), HostError> {
    let mut parents = BTreeSet::new();
    add_file_link_parents(root, alias, &mut parents, &mut plan.aliases)?;
    for parent in parents {
        if plan.insert_non_recursive(parent.clone()) {
            register(&parent)?;
        }
    }
    Ok(())
}

fn add_file_link_parents(
    root: &RootSpec,
    alias: &Path,
    parents: &mut BTreeSet<PathBuf>,
    aliases: &mut WatchAliases,
) -> Result<(), HostError> {
    if !root.policy.includes_file(alias)? && !root.policy.can_descend(alias)? {
        return Ok(());
    }
    // Resolve as much as exists, preserving missing target components for recreation.
    let Some(target) = resolve_watch_alias(alias)? else {
        return Ok(());
    };
    aliases
        .files
        .entry(target.clone())
        .or_default()
        .insert(alias.to_path_buf());
    add_existing_parent(&target, parents)?;
    Ok(())
}

fn resolve_watch_alias(alias: &Path) -> Result<Option<PathBuf>, HostError> {
    if watch_path_result(alias, "inspect alias", fs::symlink_metadata(alias))?
        .is_some_and(|metadata| metadata.is_symlink())
    {
        let Some(link) = watch_path_result(alias, "read link", fs::read_link(alias))? else {
            return Ok(None);
        };
        return resolve_missing_path(&alias.parent().unwrap_or(Path::new("")).join(link));
    }
    resolve_missing_path(alias)
}

#[cfg(test)]
std::thread_local! {
    static RESOLVE_MISSING_PATH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn resolve_missing_path(path: &Path) -> Result<Option<PathBuf>, HostError> {
    #[cfg(test)]
    RESOLVE_MISSING_PATH_CALLS.with(|calls| calls.set(calls.get() + 1));
    for ancestor in path.ancestors() {
        if let Some(canonical) =
            watch_path_result(ancestor, "resolve link target", fs::canonicalize(ancestor))?
        {
            return Ok(Some(
                canonical.join(path.strip_prefix(ancestor).expect("path ancestor")),
            ));
        }
    }
    Ok(None)
}

fn watch_path_result<T>(
    path: &Path,
    action: &str,
    result: std::io::Result<T>,
) -> Result<Option<T>, HostError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(watcher_error(format!(
            "could not {action} {}: {error}",
            path.display()
        ))),
    }
}

fn is_topology_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    )
}

#[derive(Default)]
struct NormalizedEvent {
    changes: Vec<WorkspaceChange>,
    refresh_registration: bool,
}

struct RecursivePruningState<'a> {
    pruned_directories: &'a mut BTreeSet<PathBuf>,
    included_directories: &'a BTreeSet<PathBuf>,
    prefilter: Option<&'a RecursivePrefilter>,
}

#[cfg(test)]
fn normalize_event(
    root: &RootSpec,
    root_is_file: bool,
    event: &Event,
) -> Result<NormalizedEvent, HostError> {
    normalize_event_with_pruning(root, root_is_file, event, None)
}

fn normalize_event_with_pruning(
    root: &RootSpec,
    root_is_file: bool,
    event: &Event,
    mut pruning: Option<&mut RecursivePruningState<'_>>,
) -> Result<NormalizedEvent, HostError> {
    let mut normalized = NormalizedEvent::default();
    if event.need_rescan() || matches!(event.kind, EventKind::Any | EventKind::Other) {
        root.policy.invalidate()?;
        normalized.changes.push(WorkspaceChange::Rescan);
        normalized.refresh_registration = true;
        return Ok(normalized);
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return Ok(normalized);
    }
    let topology_event = is_topology_event(event.kind);
    let control_paths = topology_control_paths(root, topology_event);
    for (index, path) in event.paths.iter().enumerate() {
        let known_pruned = pruning.as_deref().map(|state| &*state.pruned_directories);
        if let Some(change) =
            normalize_policy_change(root, path, topology_event, &control_paths, known_pruned)?
        {
            normalized.changes.push(change);
            normalized.refresh_registration = true;
            continue;
        }
        if path == &root.path && !root_is_file {
            normalized.changes.push(WorkspaceChange::Rescan);
            normalized.refresh_registration |= topology_event;
            continue;
        }
        let Some(relative) = relative_change_path(root, root_is_file, path) else {
            continue;
        };
        // Drop interior events from subtrees that were already excluded in the
        // last committed watch plan (or exceed static max_depth) so removals
        // inside storage or ignored trees cannot trigger spurious watch jobs,
        // without swallowing deletions for formerly indexed directories that
        // dynamically became excluded.
        if let Some(state) = pruning.as_deref()
            && is_known_pruned_path(root, path, &relative, state.pruned_directories)
        {
            continue;
        }
        // Rename sources and deletions must clear formerly indexed entries even if
        // current rules reject the path, or it cannot be inspected any more.
        if is_removed_path(event.kind, index) {
            normalized.changes.push(
                if matches!(event.kind, EventKind::Remove(RemoveKind::File)) {
                    WorkspaceChange::Delete(relative)
                } else {
                    WorkspaceChange::DeletePrefix(relative)
                },
            );
            continue;
        }
        let metadata = watch_path_result(path, "inspect changed path", fs::symlink_metadata(path))?;
        let Some(metadata) = metadata else {
            normalized
                .changes
                .push(WorkspaceChange::DeletePrefix(relative));
            continue;
        };
        if let Some(state) = pruning.as_deref()
            && let Some(excluded_ancestor) = first_excluded_ancestor(root, &relative)?
        {
            // A previously included directory that dynamically flipped to
            // excluded (e.g. gained storage lock markers) must rescan to clear
            // formerly indexed entries and update the pruned snapshot.
            if state.included_directories.contains(&excluded_ancestor)
                && let Ok(scope) = excluded_ancestor.strip_prefix(&root.path)
            {
                normalized
                    .changes
                    .push(WorkspaceChange::RescanDirectory(scope.to_path_buf()));
                normalized.refresh_registration = true;
            }
            continue;
        }
        let metadata = if metadata.is_symlink() {
            normalized.refresh_registration |= topology_event;
            if !root.follow {
                continue;
            }
            if !root.policy.includes_file(path)? && !root.policy.can_descend(path)? {
                continue;
            }
            normalized.refresh_registration = true;
            let Some(metadata) =
                watch_path_result(path, "inspect changed link target", fs::metadata(path))?
            else {
                normalized
                    .changes
                    .push(WorkspaceChange::DeletePrefix(relative));
                continue;
            };
            metadata
        } else {
            metadata
        };
        normalize_existing_entry(
            root,
            path,
            relative,
            event.kind,
            topology_event,
            &metadata,
            pruning.as_deref_mut(),
            &mut normalized,
        )?;
    }
    Ok(normalized)
}

#[allow(clippy::too_many_arguments)]
fn normalize_existing_entry(
    root: &RootSpec,
    path: &Path,
    relative: PathBuf,
    event_kind: EventKind,
    topology_event: bool,
    metadata: &fs::Metadata,
    pruning: Option<&mut RecursivePruningState<'_>>,
    normalized: &mut NormalizedEvent,
) -> Result<(), HostError> {
    let depth = relative.components().count();
    if metadata.is_dir() {
        let controls_before_descend = root.policy.control_paths();
        if root.recursive
            && root.max_depth.is_none_or(|maximum| depth < maximum)
            && root.policy.can_descend(path)?
        {
            normalized.refresh_registration |= topology_event;
            normalized
                .changes
                .push(WorkspaceChange::RescanDirectory(relative));
        } else {
            // Compare against the post-invalidation control list so unrelated
            // dynamic controls cleared by `invalidate()` do not force a refresh.
            let discovered_control = topology_event
                && root
                    .policy
                    .control_paths()
                    .iter()
                    .any(|control| !controls_before_descend.contains(control));
            if discovered_control {
                normalized.refresh_registration = true;
            }
            if let Some(state) = pruning {
                if state.included_directories.contains(path) {
                    normalized
                        .changes
                        .push(WorkspaceChange::RescanDirectory(relative));
                    normalized.refresh_registration = true;
                } else if matches!(event_kind, EventKind::Create(_)) && !discovered_control {
                    // Record newly created excluded directories in the prefilter
                    // so subsequent build bursts are dropped without a restart.
                    state.pruned_directories.insert(path.to_path_buf());
                    if let Some(prefilter) = state.prefilter {
                        prefilter.add_pruned_directory(path.to_path_buf());
                    }
                }
            }
        }
    } else if metadata.is_file()
        && (root.recursive || depth <= 1)
        && root.max_depth.is_none_or(|maximum| depth <= maximum)
        && root.policy.includes_file(path)?
    {
        // Do not suppress empty/oversized files: rescanning removes their
        // previous indexed contents when they stop satisfying size limits.
        normalized.changes.push(WorkspaceChange::Upsert(relative));
    }
    Ok(())
}

fn is_known_pruned_path(
    root: &RootSpec,
    path: &Path,
    relative: &Path,
    pruned_directories: &BTreeSet<PathBuf>,
) -> bool {
    if root
        .max_depth
        .is_some_and(|maximum| relative.components().count() > maximum)
    {
        return true;
    }
    has_pruned_strict_ancestor(&root.path, path, pruned_directories)
}

fn first_excluded_ancestor(root: &RootSpec, relative: &Path) -> Result<Option<PathBuf>, HostError> {
    let Some(parent) = relative.parent() else {
        return Ok(None);
    };
    let mut ancestor = root.path.clone();
    for component in parent.components() {
        ancestor.push(component);
        if !root.policy.can_descend(&ancestor)? {
            return Ok(Some(ancestor));
        }
    }
    Ok(None)
}

fn topology_control_paths(root: &RootSpec, topology_event: bool) -> Vec<PathBuf> {
    if topology_event {
        root.policy.control_paths()
    } else {
        Vec::new()
    }
}

fn normalize_policy_change(
    root: &RootSpec,
    path: &Path,
    topology_event: bool,
    control_paths: &[PathBuf],
    known_pruned_directories: Option<&BTreeSet<PathBuf>>,
) -> Result<Option<WorkspaceChange>, HostError> {
    if topology_event
        && ((root.path.starts_with(path) && path != root.path)
            || control_paths
                .iter()
                .any(|control| control != path && control.starts_with(path)))
    {
        root.policy.invalidate()?;
        return Ok(Some(WorkspaceChange::Rescan));
    }
    // Rule changes precede ordinary hidden/ignored-file checks.
    if let Some(directory) = root.policy.control_file_changed(path)? {
        return Ok(Some(WorkspaceChange::RescanDirectory(directory)));
    }
    if let Some(pruned_directories) = known_pruned_directories
        && let Some(relative) = relative_change_path(root, false, path)
        && is_known_pruned_path(root, path, &relative, pruned_directories)
    {
        return Ok(None);
    }
    if topology_event
        && watch_path_result(path, "inspect policy path", fs::symlink_metadata(path))?
            .is_some_and(|metadata| metadata.is_dir() || metadata.is_symlink())
    {
        // Replaced directories and links must not inherit cached rules. Inspect
        // the entry itself so excluded or unfollowed links need no target access.
        root.policy.invalidate()?;
    }
    Ok(None)
}

fn is_removed_path(kind: EventKind, index: usize) -> bool {
    matches!(
        kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    ) || (matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::Both))) && index == 0)
}

fn relative_change_path(root: &RootSpec, root_is_file: bool, path: &Path) -> Option<PathBuf> {
    if root_is_file && path == root.path {
        return root.path.file_name().map(PathBuf::from);
    }
    path.strip_prefix(&root.path)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn schedule_flush(
    config: &NativeWatcherConfig,
    debounce_deadline: &mut Option<Instant>,
    max_wait_deadline: &mut Option<Instant>,
) {
    let now = Instant::now();
    *debounce_deadline = Some(now + config.debounce);
    max_wait_deadline.get_or_insert(now + config.max_wait);
}

async fn flush_changes(
    changes: &mut ChangeSet,
    sender: &mpsc::Sender<WorkspaceChangeBatch>,
    close: &CancellationToken,
) -> bool {
    if changes.is_empty() {
        return true;
    }
    let batch = changes.take_batch();
    tokio::select! {
        () = close.cancelled() => false,
        result = sender.send(batch) => result.is_ok(),
    }
}

async fn sleep_until_option(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn deadline_wait(deadline: Option<std::time::Instant>) {
    sleep_until_option(deadline.map(Instant::from_std)).await;
}

fn retry_delay(consecutive_errors: u32) -> Duration {
    let exponent = consecutive_errors.saturating_sub(1).min(6);
    Duration::from_millis((100 * 2_u64.pow(exponent)).min(5_000))
}

fn normalize_config(mut config: NativeWatcherConfig) -> NativeWatcherConfig {
    config.raw_event_capacity = config.raw_event_capacity.max(1);
    config.batch_capacity = config.batch_capacity.max(1);
    config
}

fn check_control(control: &TaskControl) -> Result<(), HostError> {
    if control.cancellation.is_cancelled() {
        return Err(HostError::cancelled(
            "native watcher operation was cancelled",
        ));
    }
    if control
        .deadline
        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        return Err(HostError::deadline_exceeded(
            "native watcher operation exceeded its deadline",
        ));
    }
    Ok(())
}

fn lock_task(
    mutex: &StdMutex<Option<JoinHandle<()>>>,
) -> std::sync::MutexGuard<'_, Option<JoinHandle<()>>> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PathPolicy;
    use notify::event::{AccessKind, AccessMode, CreateKind, Flag};
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Default)]
    pub(super) struct RecordingBackend {
        opens: Arc<AtomicUsize>,
        adds: Arc<AtomicUsize>,
        removes: Arc<AtomicUsize>,
        commits: Arc<AtomicUsize>,
        on_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl RecordingBackend {
        pub(super) fn paths_mut(&mut self) -> Box<dyn PathsMut + '_> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            Box::new(RecordingPathsMut { backend: self })
        }

        fn opens(&self) -> usize {
            self.opens.load(Ordering::Relaxed)
        }

        fn adds(&self) -> usize {
            self.adds.load(Ordering::Relaxed)
        }

        fn commits(&self) -> usize {
            self.commits.load(Ordering::Relaxed)
        }
    }

    struct RecordingPathsMut<'a> {
        backend: &'a mut RecordingBackend,
    }

    impl PathsMut for RecordingPathsMut<'_> {
        fn add(&mut self, _path: &Path, _recursive_mode: RecursiveMode) -> notify::Result<()> {
            self.backend.adds.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn remove(&mut self, _path: &Path) -> notify::Result<()> {
            self.backend.removes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn commit(self: Box<Self>) -> notify::Result<()> {
            self.backend.commits.fetch_add(1, Ordering::Relaxed);
            if let Some(callback) = &self.backend.on_commit {
                callback();
            }
            Ok(())
        }
    }

    fn recording_recursive_watcher(
        root: &RootSpec,
        backend: RecordingBackend,
    ) -> (NativeWatcher, RecursivePrefilter) {
        let prefilter = RecursivePrefilter::new(root);
        let watcher = NativeWatcher {
            backend: WatchBackend::Recording(backend),
            registrations: BTreeMap::new(),
            aliases: WatchAliases::default(),
            pruned_directories: BTreeSet::new(),
            included_directories: BTreeSet::new(),
            control_index: None,
            prefilter: Some(prefilter.clone()),
            force_recursive_root: true,
        };
        (watcher, prefilter)
    }

    #[cfg(unix)]
    fn recording_non_recursive_watcher(backend: RecordingBackend) -> NativeWatcher {
        NativeWatcher {
            backend: WatchBackend::Recording(backend),
            registrations: BTreeMap::new(),
            aliases: WatchAliases::default(),
            pruned_directories: BTreeSet::new(),
            included_directories: BTreeSet::new(),
            control_index: None,
            prefilter: None,
            force_recursive_root: false,
        }
    }

    #[cfg(unix)]
    fn reset_resolve_missing_path_calls() {
        RESOLVE_MISSING_PATH_CALLS.with(|calls| calls.set(0));
    }

    #[cfg(unix)]
    fn resolve_missing_path_calls() -> usize {
        RESOLVE_MISSING_PATH_CALLS.with(std::cell::Cell::get)
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct ImplicitIgnoreTestPolicy {
        use_default_ignores: bool,
        explicit_controls: Vec<PathBuf>,
    }

    #[cfg(unix)]
    impl PathPolicy for ImplicitIgnoreTestPolicy {
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with('.')))
        }

        fn can_descend(&self, _path: &Path) -> Result<bool, HostError> {
            Ok(true)
        }

        fn control_paths(&self) -> Vec<PathBuf> {
            self.explicit_controls.clone()
        }

        fn is_implicit_control_file(&self, path: &Path) -> bool {
            self.use_default_ignores
                && path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|name| matches!(name, ".gitignore" | ".ignore" | ".rgignore"))
        }
    }

    #[test]
    fn access_events_do_not_displace_changes_or_report_overflow() {
        let (sender, mut receiver) = mpsc::channel(1);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        for kind in [
            AccessKind::Read,
            AccessKind::Open(AccessMode::Any),
            AccessKind::Close(AccessMode::Read),
            AccessKind::Close(AccessMode::Write),
        ] {
            for _ in 0..DEFAULT_RAW_EVENT_CAPACITY {
                enqueue_event(
                    Ok(Event::new(EventKind::Access(kind))),
                    &sender,
                    &overflowed,
                    &overflow_notify,
                    None,
                );
            }
        }
        let change =
            Event::new(EventKind::Create(CreateKind::File)).add_path(PathBuf::from("tracked.rs"));
        enqueue_event(
            Ok(change.clone()),
            &sender,
            &overflowed,
            &overflow_notify,
            None,
        );
        assert!(!overflowed.load(Ordering::Acquire));
        assert_eq!(receiver.try_recv().expect("change").expect("event"), change);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn raw_queue_preserves_rescan_flags_and_backend_errors() {
        let (sender, mut receiver) = mpsc::channel(2);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        let event =
            Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any))).set_flag(Flag::Rescan);
        enqueue_event(
            Ok(event.clone()),
            &sender,
            &overflowed,
            &overflow_notify,
            None,
        );
        enqueue_event(
            Err(notify::Error::generic("watcher interrupted")),
            &sender,
            &overflowed,
            &overflow_notify,
            None,
        );
        assert_eq!(receiver.try_recv().expect("rescan").expect("event"), event);
        assert!(receiver.try_recv().expect("backend error").is_err());
        assert!(!overflowed.load(Ordering::Acquire));

        let temporary = tempfile::tempdir().expect("fixture");
        let root = test_root(temporary.path(), temporary.path().join(".rules"));
        let normalized = normalize_event(&root, false, &event).expect("rescan event");
        assert_eq!(normalized.changes, vec![WorkspaceChange::Rescan]);
        assert!(normalized.refresh_registration);
    }

    #[test]
    fn actionable_events_still_report_raw_queue_overflow() {
        let (sender, _receiver) = mpsc::channel(1);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        for _ in 0..2 {
            enqueue_event(
                Ok(Event::new(EventKind::Create(CreateKind::File))),
                &sender,
                &overflowed,
                &overflow_notify,
                None,
            );
        }
        assert!(overflowed.load(Ordering::Acquire));
    }

    #[test]
    fn watcher_recovery_uses_node_backoff_schedule() {
        let expected = [100, 200, 400, 800, 1_600, 3_200, 5_000, 5_000];
        assert_eq!(
            (1..=8)
                .map(|attempt| retry_delay(attempt).as_millis())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[derive(Debug)]
    struct TestPolicy {
        excluded: PathBuf,
        control_file: PathBuf,
        invalidations: AtomicUsize,
    }

    impl PathPolicy for TestPolicy {
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!path.starts_with(&self.excluded) && path != self.control_file)
        }

        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!path.starts_with(&self.excluded))
        }

        fn control_file_changed(&self, path: &Path) -> Result<Option<PathBuf>, HostError> {
            if path != self.control_file {
                return Ok(None);
            }
            Ok(Some(PathBuf::new()))
        }

        fn control_paths(&self) -> Vec<PathBuf> {
            vec![self.control_file.clone()]
        }

        fn invalidate(&self) -> Result<(), HostError> {
            self.invalidations.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    fn test_root(path: &Path, control_file: PathBuf) -> RootSpec {
        RootSpec::new(
            path.to_path_buf(),
            Arc::new(TestPolicy {
                excluded: path.join("blocked"),
                control_file,
                invalidations: AtomicUsize::new(0),
            }),
        )
    }

    #[test]
    fn watch_registration_prunes_excluded_trees_and_preserves_external_controls() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join("selected/deeper")).expect("selected directories");
        fs::create_dir_all(root.join("blocked/deep/deeper")).expect("excluded directories");
        fs::create_dir_all(temporary.path().join("config")).expect("external config directory");
        let spec = test_root(&root, temporary.path().join("config/missing/.ignore"));
        let mut registered = Vec::new();
        let plan = watch_directories(&spec, false, &mut |path| {
            registered.push(path.to_path_buf());
            Ok(())
        })
        .expect("watch paths");
        let paths = plan.directories;
        assert!(paths.contains_key(&root));
        assert!(paths.contains_key(&root.join("selected/deeper")));
        assert!(paths.contains_key(&temporary.path().join("config")));
        assert!(
            !paths
                .keys()
                .any(|path| path.starts_with(root.join("blocked")))
        );
        let parent = registered
            .iter()
            .position(|path| path == &root.join("selected"))
            .expect("parent watch");
        let child = registered
            .iter()
            .position(|path| path == &root.join("selected/deeper"))
            .expect("child watch");
        assert!(parent < child, "register before visiting children");
    }

    #[cfg(unix)]
    #[test]
    fn excluded_symlink_loops_do_not_block_registration_or_event_normalization() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("root");
        let excluded = root.join("blocked");
        std::os::unix::fs::symlink("blocked", &excluded).expect("excluded loop");
        let mut spec = test_root(&root, root.join(".rules"));
        spec.follow = true;
        let plan = watch_directories(&spec, false, &mut |_| Ok(())).expect("watch plan");
        assert!(plan.directories.contains_key(&root));
        assert!(!plan.directories.contains_key(&excluded));
        for kind in [
            EventKind::Create(CreateKind::Any),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
        ] {
            let event = Event::new(kind).add_path(excluded.clone());
            assert!(
                normalize_event(&spec, false, &event)
                    .expect("excluded link event")
                    .changes
                    .is_empty()
            );
        }
        let removed = Event::new(EventKind::Remove(RemoveKind::File)).add_path(excluded);
        assert_eq!(
            normalize_event(&spec, false, &removed)
                .expect("removal still clears previously indexed entries")
                .changes,
            vec![WorkspaceChange::Delete("blocked".into())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn selected_symlink_loops_fail_only_when_following_is_enabled() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("root");
        let link = root.join("selected");
        std::os::unix::fs::symlink("selected", &link).expect("selected loop");
        let mut spec = test_root(&root, root.join(".rules"));
        let event = Event::new(EventKind::Create(CreateKind::Any)).add_path(link);
        watch_directories(&spec, false, &mut |_| Ok(())).expect("unfollowed loop");
        assert!(
            normalize_event(&spec, false, &event)
                .expect("unfollowed topology event")
                .changes
                .is_empty()
        );
        spec.follow = true;
        let error = watch_directories(&spec, false, &mut |_| Ok(()))
            .err()
            .expect("selected loop");
        assert!(error.to_string().contains("inspect link target"));
        let error = normalize_event(&spec, false, &event)
            .err()
            .expect("selected link event");
        assert!(error.to_string().contains("inspect changed link target"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_control_events_precede_ordinary_exclusion_rules() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("root");
        let control = root.join("blocked");
        std::os::unix::fs::symlink("blocked", &control).expect("control loop");
        let mut spec = test_root(&root, control.clone());
        spec.follow = true;
        let event = Event::new(EventKind::Create(CreateKind::Any)).add_path(control);
        let normalized = normalize_event(&spec, false, &event).expect("control event");
        assert!(normalized.refresh_registration);
        assert_eq!(
            normalized.changes,
            vec![WorkspaceChange::RescanDirectory(PathBuf::new())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn alias_snapshots_detect_intermediate_retargets_without_timestamp_changes() {
        let temporary = tempfile::tempdir().expect("fixture");
        let parent = temporary.path().canonicalize().expect("parent");
        let root = parent.join("workspace");
        fs::create_dir(&root).expect("workspace");
        let first = parent.join("first.rs");
        let second = parent.join("second.rs");
        fs::write(&first, "first").expect("first target");
        fs::write(&second, "second").expect("second target");
        let intermediate = parent.join("intermediate");
        let alias = root.join("alias.rs");
        std::os::unix::fs::symlink(&first, &intermediate).expect("intermediate link");
        std::os::unix::fs::symlink(&intermediate, &alias).expect("source alias");
        let mut spec = test_root(&root, root.join(".rules"));
        spec.follow = true;
        let plan = watch_directories(&spec, false, &mut |_| Ok(())).expect("watch plan");
        assert!(plan.aliases.changed_paths().is_empty());
        let alias_modified = fs::symlink_metadata(&alias)
            .expect("alias metadata")
            .modified()
            .expect("alias time");
        fs::remove_file(&intermediate).expect("remove old link");
        std::os::unix::fs::symlink(&second, &intermediate).expect("retarget link");
        assert_eq!(
            fs::symlink_metadata(&alias)
                .expect("alias metadata")
                .modified()
                .expect("alias time"),
            alias_modified
        );
        assert_eq!(plan.aliases.changed_paths(), vec![alias.clone()]);
        let event = Event::new(EventKind::Modify(ModifyKind::Metadata(
            notify::event::MetadataKind::WriteTime,
        )))
        .add_path(alias);
        assert!(
            normalize_event(&spec, false, &event)
                .expect("retarget event")
                .refresh_registration
        );
    }

    #[cfg(unix)]
    #[test]
    fn watch_registration_rejects_unreadable_subdirectories() {
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir().expect("fixture");
        let child = temporary.path().join("restricted");
        fs::create_dir(&child).expect("restricted directory");
        let permissions = fs::metadata(&child).expect("metadata").permissions();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o000)).expect("restrict access");
        if fs::read_dir(&child).is_ok() {
            fs::set_permissions(&child, permissions).expect("restore permissions");
            eprintln!(
                "Skipping permission failure injection: this user can read chmod 000 directories."
            );
            return;
        }
        let spec = test_root(temporary.path(), temporary.path().join(".rules"));
        let result = watch_directories(&spec, false, &mut |_| Ok(()));
        fs::set_permissions(&child, permissions).expect("restore permissions");
        let error = result
            .err()
            .expect("unreadable directories must fail watch registration");
        assert!(error.to_string().contains("read directory"));
        assert!(error.to_string().contains("restricted"));
    }

    #[test]
    fn removed_or_renamed_sources_are_not_lost_to_current_selection_rules() {
        let temporary = tempfile::tempdir().expect("fixture");
        let spec = test_root(temporary.path(), temporary.path().join(".rules"));
        let old = temporary.path().join("blocked/old.rs");
        fs::create_dir_all(old.parent().expect("old parent")).expect("blocked directory");
        // A rename source can already have been recreated before delivery.
        fs::write(&old, "replacement").expect("replacement file");
        let destination = temporary.path().join("new.rs");
        fs::write(&destination, "renamed source").expect("destination");
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(old.clone())
            .add_path(destination);
        assert_eq!(
            normalize_event(&spec, false, &event)
                .expect("rename")
                .changes,
            vec![
                WorkspaceChange::DeletePrefix(PathBuf::from("blocked/old.rs")),
                WorkspaceChange::Upsert(PathBuf::from("new.rs")),
            ]
        );
        let event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(old);
        assert_eq!(
            normalize_event(&spec, false, &event)
                .expect("deletion")
                .changes,
            vec![WorkspaceChange::Delete(PathBuf::from("blocked/old.rs"))]
        );
    }

    #[test]
    fn external_control_changes_invalidate_policy_before_normal_filtering() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        let control = temporary.path().join("external.ignore");
        let spec = test_root(&root, control.clone());
        let event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(control);
        let result = normalize_event(&spec, false, &event).expect("control change");
        assert!(result.refresh_registration);
        assert_eq!(
            result.changes,
            vec![WorkspaceChange::RescanDirectory(PathBuf::new())]
        );
    }

    #[test]
    fn ordinary_file_creation_does_not_reenumerate_all_watch_directories() {
        let temporary = tempfile::tempdir().expect("fixture");
        let path = temporary.path().join("new.rs");
        fs::write(&path, "fn new() {}").expect("new file");
        let spec = test_root(temporary.path(), temporary.path().join(".rules"));
        let event = Event::new(EventKind::Create(CreateKind::File)).add_path(path);
        let result = normalize_event(&spec, false, &event).expect("creation");
        assert!(!result.refresh_registration);
        assert_eq!(
            result.changes,
            vec![WorkspaceChange::Upsert(PathBuf::from("new.rs"))]
        );
    }
    #[test]
    fn unknown_events_discard_cached_rules_before_reconciliation() {
        let temporary = tempfile::tempdir().expect("fixture");
        let policy = Arc::new(TestPolicy {
            excluded: temporary.path().join("blocked"),
            control_file: temporary.path().join(".rules"),
            invalidations: AtomicUsize::new(0),
        });
        let spec = RootSpec::new(temporary.path().to_path_buf(), policy.clone());
        let result = normalize_event(&spec, false, &Event::new(EventKind::Any)).expect("reconcile");
        assert_eq!(policy.invalidations.load(Ordering::Relaxed), 1);
        assert!(result.refresh_registration);
        assert_eq!(result.changes, vec![WorkspaceChange::Rescan]);
    }
    #[cfg(unix)]
    #[test]
    fn canonical_directory_events_and_rename_sources_use_the_discovered_alias() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("root");
        let real = root.join("z-real");
        fs::create_dir(&real).expect("target directory");
        std::os::unix::fs::symlink(&real, root.join("a-alias")).expect("directory alias");
        let mut spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let plan = watch_directories(&spec, false, &mut |_| Ok(())).expect("watch plan");
        assert!(plan.directories.contains_key(&root.join("a-alias")));
        assert!(!plan.directories.contains_key(&real));
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(real.join("old.rs"))
            .add_path(real.join("new.rs"));
        let translated = plan.aliases.translated_events(&event);
        assert_eq!(translated.len(), 2);
        assert_eq!(
            translated[0].kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
        );
        assert_eq!(translated[0].paths, vec![root.join("a-alias/old.rs")]);
        assert_eq!(
            translated[1].kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::To))
        );
        assert_eq!(translated[1].paths, vec![root.join("a-alias/new.rs")]);
    }

    #[test]
    fn replacement_directories_discard_cached_ignore_rules_before_matching() {
        let temporary = tempfile::tempdir().expect("fixture");
        let replacement = temporary.path().join("replacement");
        fs::create_dir(&replacement).expect("replacement directory");
        let policy = Arc::new(TestPolicy {
            excluded: temporary.path().join("blocked"),
            control_file: temporary.path().join(".rules"),
            invalidations: AtomicUsize::new(0),
        });
        let spec = RootSpec::new(temporary.path().to_path_buf(), policy.clone());
        let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(replacement);
        let result = normalize_event(&spec, false, &event).expect("new directory");
        assert_eq!(policy.invalidations.load(Ordering::Relaxed), 1);
        assert_eq!(
            result.changes,
            vec![WorkspaceChange::RescanDirectory("replacement".into())]
        );
    }
    #[derive(Debug)]
    struct MarkerPolicy {
        directory: PathBuf,
        marker: PathBuf,
        controls: StdMutex<Vec<PathBuf>>,
    }

    impl PathPolicy for MarkerPolicy {
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            self.can_descend(path)
        }

        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            if path.starts_with(&self.directory) && self.marker.exists() {
                *self.controls.lock().expect("controls") = vec![self.marker.clone()];
                return Ok(false);
            }
            Ok(!path.starts_with(&self.marker))
        }

        fn control_paths(&self) -> Vec<PathBuf> {
            self.controls.lock().expect("controls").clone()
        }

        fn invalidate(&self) -> Result<(), HostError> {
            // Mirror production `ScanPolicy::invalidate`, which drops
            // dynamically discovered marker paths until rediscovery.
            self.controls.lock().expect("controls").clear();
            Ok(())
        }
    }

    #[test]
    fn a_dynamically_discovered_marker_keeps_only_the_rejected_directory_watch() {
        let temporary = tempfile::tempdir().expect("fixture");
        let directory = temporary.path().join("nested");
        let marker = directory.join(".git");
        fs::create_dir_all(marker.join("objects/deep")).expect("marker subtree");
        fs::create_dir_all(directory.join("src/deep")).expect("source subtree");
        let policy = Arc::new(MarkerPolicy {
            directory: directory.clone(),
            marker: marker.clone(),
            controls: StdMutex::new(Vec::new()),
        });
        let spec = RootSpec::new(temporary.path().to_path_buf(), policy);
        let (sender, _receiver) = mpsc::channel(32);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            Some(Duration::from_secs(60)),
        )
        .expect("watcher");
        assert!(
            watcher.registrations.contains_key(&directory),
            "retain marker observation"
        );
        assert!(!watcher.registrations.contains_key(&marker));
        assert!(!watcher.registrations.contains_key(&directory.join("src")));
        fs::remove_dir_all(&marker).expect("remove directory marker");
        watcher
            .refresh(&spec, false, false)
            .expect("reopen subtree");
        assert!(
            watcher
                .registrations
                .contains_key(&directory.join("src/deep"))
        );
        fs::write(&marker, "marker file").expect("create file marker");
        watcher
            .refresh(&spec, false, false)
            .expect("close subtree again");
        assert!(watcher.registrations.contains_key(&directory));
        assert!(!watcher.registrations.contains_key(&directory.join("src")));
        assert!(
            !watcher
                .registrations
                .contains_key(&directory.join("src/deep"))
        );
    }

    #[test]
    fn recursive_watch_plan_uses_single_recursive_root_plus_parent_and_external_controls() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        fs::create_dir_all(root.join("selected/deeper/leaf")).expect("selected subdirs");
        fs::create_dir_all(root.join("blocked/deep")).expect("excluded subdirs");
        let config = base.join("config");
        fs::create_dir_all(&config).expect("external config");
        let spec = test_root(&root, config.join("missing/.ignore"));

        let plan = recursive_watch_plan(&spec).expect("recursive plan");
        assert_eq!(plan.directories.get(&root), Some(&RecursiveMode::Recursive));
        assert_eq!(
            plan.directories.get(&base),
            Some(&RecursiveMode::NonRecursive)
        );
        assert_eq!(
            plan.directories.get(&config),
            Some(&RecursiveMode::NonRecursive)
        );
        assert_eq!(plan.directories.len(), 3);
        assert!(plan.pruned_directories.contains(&root.join("blocked")));
        assert!(plan.included_directories.contains(&root.join("selected")));
    }

    #[cfg(unix)]
    #[test]
    fn recursive_watch_plan_discovers_nested_ignore_symlinks_without_follow() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        let external_config = base.join("external-config");
        let missing_config = base.join("missing-config");
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::create_dir_all(&external_config).expect("external config dir");
        fs::create_dir_all(&missing_config).expect("missing config dir");
        let target = external_config.join("rules");
        fs::write(&target, "generated.rs\n").expect("external rules");
        let alias = root.join("src/.gitignore");
        std::os::unix::fs::symlink(&target, &alias).expect("nested ignore symlink");
        let missing_target = missing_config.join("rules");
        let missing_alias = root.join("src/.ignore");
        std::os::unix::fs::symlink(&missing_target, &missing_alias)
            .expect("dangling nested ignore symlink");

        let spec = RootSpec::new(
            root.clone(),
            Arc::new(ImplicitIgnoreTestPolicy {
                use_default_ignores: true,
                explicit_controls: Vec::new(),
            }),
        );
        assert!(!spec.follow);
        let plan = recursive_watch_plan(&spec).expect("recursive plan");
        assert_eq!(plan.directories.get(&root), Some(&RecursiveMode::Recursive));
        assert_eq!(
            plan.directories.get(&external_config),
            Some(&RecursiveMode::NonRecursive)
        );
        assert_eq!(
            plan.directories.get(&missing_config),
            Some(&RecursiveMode::NonRecursive)
        );
        assert!(!plan.directories.contains_key(&root.join("src")));
        assert!(
            plan.aliases
                .files
                .get(&target)
                .is_some_and(|aliases| aliases.contains(&alias))
        );
        assert!(
            plan.aliases
                .files
                .get(&missing_target)
                .is_some_and(|aliases| aliases.contains(&missing_alias))
        );
    }

    #[cfg(unix)]
    #[test]
    fn disabling_default_ignores_skips_implicit_ignore_symlinks_but_keeps_explicit_controls() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        let implicit_dir = base.join("outside-implicit");
        let explicit_dir = base.join("outside-explicit");
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::create_dir_all(&implicit_dir).expect("implicit dir");
        fs::create_dir_all(&explicit_dir).expect("explicit dir");
        let implicit_target = implicit_dir.join("rules");
        fs::write(&implicit_target, "ignored.rs\n").expect("implicit rules");
        let explicit_rules = explicit_dir.join("explicit.ignore");
        fs::write(&explicit_rules, "explicit.rs\n").expect("explicit rules");

        let disabled_spec = RootSpec::new(
            root.clone(),
            Arc::new(ImplicitIgnoreTestPolicy {
                use_default_ignores: false,
                explicit_controls: Vec::new(),
            }),
        );
        let (mut watcher, _prefilter) =
            recording_recursive_watcher(&disabled_spec, RecordingBackend::default());
        watcher
            .refresh(&disabled_spec, false, false)
            .expect("initial");

        // Adding `src/.gitignore -> /outside-implicit/rules` when default ignores
        // are disabled must not register `outside-implicit` or emit RescanDirectory("src").
        let gitignore_link = root.join("src/.gitignore");
        std::os::unix::fs::symlink(&implicit_target, &gitignore_link).expect("implicit symlink");
        let changes = watcher
            .refresh(&disabled_spec, false, true)
            .expect("refresh disabled");
        assert!(!watcher.registrations.contains_key(&implicit_dir));
        assert!(!watcher.aliases.files.contains_key(&implicit_target));
        assert!(
            !changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::from("src"))),
            "disabled default ignores must not emit RescanDirectory(src): {changes:?}"
        );

        // Explicit control paths must remain watched even with default ignores disabled.
        let explicit_spec = RootSpec::new(
            root,
            Arc::new(ImplicitIgnoreTestPolicy {
                use_default_ignores: false,
                explicit_controls: vec![explicit_rules],
            }),
        );
        let plan = recursive_watch_plan(&explicit_spec).expect("explicit plan");
        assert!(!plan.directories.contains_key(&implicit_dir));
        assert_eq!(
            plan.directories.get(&explicit_dir),
            Some(&RecursiveMode::NonRecursive)
        );
    }

    #[cfg(unix)]
    #[test]
    fn recursive_watch_plan_tracks_followed_external_links_without_registering_internal_subdirs() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        let external_dir = base.join("external-dir");
        let external_file_dir = base.join("external-file-dir");
        fs::create_dir_all(root.join("src/nested")).expect("internal subdirs");
        fs::create_dir_all(root.join("z-real/deep")).expect("internal real dir");
        fs::create_dir_all(external_dir.join("sub")).expect("external dir");
        fs::create_dir_all(&external_file_dir).expect("external file dir");
        let external_file = external_file_dir.join("target.rs");
        fs::write(&external_file, "fn target() {}").expect("external file");
        std::os::unix::fs::symlink(&external_dir, root.join("ext-dir")).expect("external dir link");
        std::os::unix::fs::symlink(&external_file, root.join("ext-file.rs"))
            .expect("external file link");
        std::os::unix::fs::symlink(root.join("z-real"), root.join("a-alias"))
            .expect("internal dir link");

        let mut spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let plan = recursive_watch_plan(&spec).expect("recursive follow plan");

        assert_eq!(plan.directories.get(&root), Some(&RecursiveMode::Recursive));
        assert_eq!(
            plan.directories.get(&base),
            Some(&RecursiveMode::NonRecursive)
        );
        assert_eq!(
            plan.directories.get(&external_dir),
            Some(&RecursiveMode::Recursive)
        );
        assert_eq!(
            plan.directories.get(&external_file_dir),
            Some(&RecursiveMode::NonRecursive)
        );
        assert_eq!(plan.directories.len(), 4);
        assert_eq!(
            plan.aliases.directories.get(&external_dir),
            Some(&root.join("ext-dir"))
        );
        assert_eq!(
            plan.aliases.directories.get(&root.join("z-real")),
            Some(&root.join("a-alias"))
        );
        assert!(
            plan.aliases
                .files
                .get(&external_file)
                .is_some_and(|aliases| aliases.contains(&root.join("ext-file.rs")))
        );
    }

    #[test]
    fn recursive_event_pruning_ignores_excluded_subtree_removals_and_preserves_controls() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().to_path_buf();
        fs::create_dir_all(root.join("blocked/deep")).expect("blocked tree");
        let policy = Arc::new(TestPolicy {
            excluded: root.join("blocked"),
            control_file: root.join("blocked/.marker"),
            invalidations: AtomicUsize::new(0),
        });
        let mut spec = RootSpec::new(root.clone(), policy.clone());
        spec.max_depth = Some(2);
        let mut pruned = BTreeSet::from([root.join("blocked")]);
        let included = BTreeSet::from([root.clone()]);

        let excluded_remove = Event::new(EventKind::Remove(RemoveKind::File))
            .add_path(root.join("blocked/deep/wal.tmp"));
        let mut state = RecursivePruningState {
            pruned_directories: &mut pruned,
            included_directories: &included,
            prefilter: None,
        };
        let normalized =
            normalize_event_with_pruning(&spec, false, &excluded_remove, Some(&mut state))
                .expect("pruned");
        assert!(normalized.changes.is_empty());
        assert!(!normalized.refresh_registration);
        assert_eq!(policy.invalidations.load(Ordering::Relaxed), 0);

        let excluded_dir_create =
            Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("blocked/deep"));
        let normalized =
            normalize_event_with_pruning(&spec, false, &excluded_dir_create, Some(&mut state))
                .expect("pruned");
        assert!(normalized.changes.is_empty());
        assert!(!normalized.refresh_registration);
        assert_eq!(policy.invalidations.load(Ordering::Relaxed), 0);

        let deep_remove =
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(root.join("a/b/too-deep.rs"));
        let normalized = normalize_event_with_pruning(&spec, false, &deep_remove, Some(&mut state))
            .expect("depth pruned");
        assert!(normalized.changes.is_empty());

        let control_remove =
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(root.join("blocked/.marker"));
        let normalized =
            normalize_event_with_pruning(&spec, false, &control_remove, Some(&mut state))
                .expect("control");
        assert_eq!(
            normalized.changes,
            vec![WorkspaceChange::RescanDirectory(PathBuf::new())]
        );
        assert!(normalized.refresh_registration);

        // Removing an ancestor of a control file forces a full rescan.
        let control_ancestor_remove =
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(root.join("blocked"));
        let normalized =
            normalize_event_with_pruning(&spec, false, &control_ancestor_remove, Some(&mut state))
                .expect("control ancestor removal");
        assert_eq!(normalized.changes, vec![WorkspaceChange::Rescan]);

        // Removing a top-level excluded directory without nested controls still clears its prefix.
        let plain_spec = test_root(&root, root.join(".rules"));
        let excluded_root_remove =
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(root.join("blocked"));
        let normalized = normalize_event_with_pruning(
            &plain_spec,
            false,
            &excluded_root_remove,
            Some(&mut state),
        )
        .expect("excluded root removal");
        assert_eq!(
            normalized.changes,
            vec![WorkspaceChange::DeletePrefix(PathBuf::from("blocked"))]
        );
    }

    #[test]
    fn recursive_pruning_preserves_removals_and_rescans_when_previously_included_dir_becomes_excluded()
     {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().to_path_buf();
        let cache = root.join("blocked");
        fs::create_dir_all(&cache).expect("formerly included dir");
        let file = cache.join("source.rs");
        fs::write(&file, "fn source() {}").expect("source");
        let spec = test_root(&root, root.join(".rules"));

        // `blocked` was included at the last committed plan (not in `pruned`).
        let mut pruned = BTreeSet::new();
        let included = BTreeSet::from([root.clone(), cache.clone()]);
        let mut state = RecursivePruningState {
            pruned_directories: &mut pruned,
            included_directories: &included,
            prefilter: None,
        };

        let remove_event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(file.clone());
        let normalized =
            normalize_event_with_pruning(&spec, false, &remove_event, Some(&mut state))
                .expect("removal");
        assert_eq!(
            normalized.changes,
            vec![WorkspaceChange::Delete(PathBuf::from("blocked/source.rs"))]
        );

        let rename_event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(file)
            .add_path(root.join("moved.rs"));
        fs::write(root.join("moved.rs"), "fn moved() {}").expect("moved");
        let normalized =
            normalize_event_with_pruning(&spec, false, &rename_event, Some(&mut state))
                .expect("rename");
        assert_eq!(
            normalized.changes,
            vec![
                WorkspaceChange::DeletePrefix(PathBuf::from("blocked/source.rs")),
                WorkspaceChange::Upsert(PathBuf::from("moved.rs")),
            ]
        );

        // A non-removal event inside a directory that flipped to excluded
        // rescans that directory so formerly indexed entries are dropped.
        let marker = cache.join("marker.tmp");
        fs::write(&marker, "lock").expect("marker");
        let create_event = Event::new(EventKind::Create(CreateKind::File)).add_path(marker);
        let normalized =
            normalize_event_with_pruning(&spec, false, &create_event, Some(&mut state))
                .expect("dynamic exclusion");
        assert_eq!(
            normalized.changes,
            vec![WorkspaceChange::RescanDirectory(PathBuf::from("blocked"))]
        );
        assert!(normalized.refresh_registration);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_watcher_registers_single_recursive_root_past_4096_subdirs() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        fs::create_dir(&root).expect("workspace");
        for index in 0..4_200 {
            fs::create_dir(root.join(format!("dir-{index:04}"))).expect("subdir");
        }
        let spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        let (sender, _receiver) = mpsc::channel(32);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            None,
        )
        .expect("macos native watcher");
        assert_eq!(watcher.registrations.len(), 2);
        assert_eq!(
            watcher.registrations.get(&root).map(|reg| reg.mode),
            Some(RecursiveMode::Recursive)
        );
        assert_eq!(
            watcher.registrations.get(&base).map(|reg| reg.mode),
            Some(RecursiveMode::NonRecursive)
        );
        watcher.refresh(&spec, false, false).expect("noop refresh");
        assert_eq!(watcher.registrations.len(), 2);
    }

    #[test]
    fn recursive_refresh_commits_once_initially_and_skips_commits_on_noop_refresh() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        fs::create_dir_all(root.join("src/a")).expect("src");
        let spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        let backend = RecordingBackend::default();
        let (mut watcher, _prefilter) = recording_recursive_watcher(&spec, backend.clone());

        watcher.refresh(&spec, false, false).expect("initial");
        assert_eq!(backend.opens(), 1);
        assert_eq!(backend.commits(), 1);
        assert_eq!(backend.adds(), 2);

        // No-op refresh and interior directory additions perform zero commits.
        watcher.refresh(&spec, false, false).expect("noop");
        assert_eq!(backend.opens(), 1);
        assert_eq!(backend.commits(), 1);

        fs::create_dir_all(root.join("src/b/c")).expect("new internal dir");
        watcher
            .refresh(&spec, false, false)
            .expect("internal dir noop");
        assert_eq!(backend.opens(), 1);
        assert_eq!(backend.commits(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn removing_ancestor_of_followed_symlink_refreshes_aliases_and_rescans_successor() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        let external = base.join("external");
        fs::create_dir_all(root.join("a")).expect("dir a");
        fs::create_dir_all(root.join("b")).expect("dir b");
        fs::create_dir_all(&external).expect("external");
        fs::write(external.join("file.rs"), "fn lib() {}").expect("external file");
        std::os::unix::fs::symlink(&external, root.join("a/link")).expect("alias a");
        std::os::unix::fs::symlink(&external, root.join("b/link")).expect("alias b");

        let mut spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let backend = RecordingBackend::default();
        let (mut watcher, _prefilter) = recording_recursive_watcher(&spec, backend);
        watcher.refresh(&spec, false, false).expect("initial");
        assert_eq!(
            watcher.aliases.directories.get(&external),
            Some(&root.join("a/link"))
        );

        let moved_out = base.join("moved-a");
        fs::rename(root.join("a"), &moved_out).expect("move ancestor out");
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(root.join("a"));
        assert!(
            watcher.registered_path_changed(&event),
            "ancestor removal must trigger alias refresh"
        );
        let changes = watcher
            .refresh(&spec, false, true)
            .expect("refresh after ancestor move");
        assert_eq!(
            watcher.aliases.directories.get(&external),
            Some(&root.join("b/link"))
        );
        assert!(changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::from("b/link"))));

        let edit = Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Content,
        )))
        .add_path(external.join("file.rs"));
        let translated = watcher.aliases.translated_events(&edit);
        assert_eq!(translated[0].paths, vec![root.join("b/link/file.rs")]);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_follow_refresh_rechecks_newly_registered_external_roots() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical temp");
        let root = base.join("workspace");
        let ext_a = base.join("ext-a");
        let ext_b = base.join("ext-b");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(&ext_a).expect("ext-a");
        fs::create_dir_all(&ext_b).expect("ext-b");
        std::os::unix::fs::symlink(&ext_a, root.join("link-a")).expect("link a");

        // Simulate a symlink to ext-b appearing right after ext-a is committed.
        let link_parent = ext_a.clone();
        let link_target = ext_b.clone();
        let created = Arc::new(AtomicBool::new(false));
        let backend = RecordingBackend {
            on_commit: Some(Arc::new(move || {
                if !created.swap(true, Ordering::AcqRel) {
                    let _ = std::os::unix::fs::symlink(&link_target, link_parent.join("link-b"));
                }
            })),
            ..RecordingBackend::default()
        };

        let mut spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let (mut watcher, _prefilter) = recording_recursive_watcher(&spec, backend);
        let changes = watcher.refresh(&spec, false, false).expect("converge");
        assert!(
            watcher.registrations.contains_key(&ext_b),
            "post-commit recheck must discover links added during initial walk"
        );
        assert_eq!(
            watcher.aliases.directories.get(&ext_b),
            Some(&root.join("link-a/link-b"))
        );
        assert!(
            changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::from(
                "link-a/link-b"
            )))
        );
    }

    #[test]
    fn excluded_subtree_events_do_not_displace_changes_or_report_overflow() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().to_path_buf();
        let canonical = fs::canonicalize(&root).expect("canonical root");
        fs::create_dir_all(root.join("blocked/deep")).expect("blocked dir");
        fs::create_dir_all(root.join("src")).expect("src dir");
        let control = root.join("blocked/.marker");
        let mut spec = test_root(&root, control.clone());
        spec.max_depth = Some(2);
        let plan = recursive_watch_plan(&spec).expect("plan");
        let control_index = ControlPathIndex::from_controls(spec.policy.control_paths());
        let prefilter = RecursivePrefilter::new(&spec);
        prefilter.update_from_plan(&spec, &plan, &control_index);

        let (sender, mut receiver) = mpsc::channel(1);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            EventKind::Remove(RemoveKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        ] {
            for _ in 0..DEFAULT_RAW_EVENT_CAPACITY {
                enqueue_event(
                    Ok(Event::new(kind).add_path(canonical.join("blocked/deep/wal.tmp"))),
                    &sender,
                    &overflowed,
                    &overflow_notify,
                    Some(&prefilter),
                );
            }
        }
        enqueue_event(
            Ok(Event::new(EventKind::Create(CreateKind::File))
                .add_path(canonical.join("a/b/too-deep.rs"))),
            &sender,
            &overflowed,
            &overflow_notify,
            Some(&prefilter),
        );
        assert!(!overflowed.load(Ordering::Acquire));
        assert!(receiver.try_recv().is_err());

        // Actionable changes, control files, rescan flags, and errors are still queued.
        let tracked =
            Event::new(EventKind::Create(CreateKind::File)).add_path(canonical.join("src/live.rs"));
        enqueue_event(
            Ok(tracked.clone()),
            &sender,
            &overflowed,
            &overflow_notify,
            Some(&prefilter),
        );
        assert!(!overflowed.load(Ordering::Acquire));
        assert_eq!(receiver.try_recv().expect("tracked").expect("ok"), tracked);

        for preserved in [
            Ok(Event::new(EventKind::Remove(RemoveKind::File))
                .add_path(canonical.join("blocked/.marker"))),
            Ok(Event::new(EventKind::Remove(RemoveKind::File))
                .add_path(canonical.join("blocked/.git"))),
            Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Content,
            )))
            .add_path(canonical.join("src/.gitignore"))),
            Ok(Event::new(EventKind::Create(CreateKind::File))
                .add_path(canonical.join("blocked/deep/wal.tmp"))
                .set_flag(Flag::Rescan)),
            Err(notify::Error::generic("backend failure")),
        ] {
            enqueue_event(
                preserved,
                &sender,
                &overflowed,
                &overflow_notify,
                Some(&prefilter),
            );
            assert!(
                receiver.try_recv().is_ok(),
                "must preserve control/rescan/error"
            );
        }
        assert!(!overflowed.load(Ordering::Acquire));
    }

    #[cfg(unix)]
    #[test]
    fn prefilter_preserves_missing_control_alias_target_and_followed_aliases_without_policy_io() {
        #[derive(Debug)]
        struct CountingPolicy {
            excluded: PathBuf,
            control_file: PathBuf,
            calls: AtomicUsize,
        }

        impl PathPolicy for CountingPolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Ok(!path.starts_with(&self.excluded))
            }

            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Ok(!path.starts_with(&self.excluded))
            }

            fn control_paths(&self) -> Vec<PathBuf> {
                vec![self.control_file.clone()]
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("canonical root");
        fs::create_dir_all(root.join("blocked/real_lib")).expect("blocked");
        // Missing control target inside an excluded directory.
        let control_alias = root.join(".gitignore");
        let missing_target = root.join("blocked/rules");
        std::os::unix::fs::symlink(&missing_target, &control_alias).expect("dangling control");
        std::os::unix::fs::symlink(root.join("blocked/real_lib"), root.join("linked"))
            .expect("followed alias");

        let policy = Arc::new(CountingPolicy {
            excluded: root.join("blocked"),
            control_file: control_alias,
            calls: AtomicUsize::new(0),
        });
        let mut spec = RootSpec::new(root.clone(), policy.clone());
        spec.follow = true;
        let plan = recursive_watch_plan(&spec).expect("plan");
        let control_index = ControlPathIndex::from_controls(spec.policy.control_paths());
        let prefilter = RecursivePrefilter::new(&spec);
        prefilter.update_from_plan(&spec, &plan, &control_index);

        let calls_after_plan = policy.calls.load(Ordering::Relaxed);
        // Prefilter must drop ordinary excluded noise without invoking policy.
        assert!(prefilter.should_drop(
            &Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("blocked/junk.o"))
        ));
        // Creating the missing control target inside `blocked/` must NOT be dropped.
        assert!(!prefilter.should_drop(
            &Event::new(EventKind::Create(CreateKind::File)).add_path(missing_target)
        ));
        // Events inside a followed alias target under `blocked/` must NOT be dropped.
        assert!(
            !prefilter.should_drop(
                &Event::new(EventKind::Create(CreateKind::File))
                    .add_path(root.join("blocked/real_lib/mod.rs"))
            )
        );
        assert_eq!(
            policy.calls.load(Ordering::Relaxed),
            calls_after_plan,
            "prefilter must never call policy or perform disk I/O"
        );
    }

    #[test]
    fn excluded_directory_creation_skips_refresh_unless_a_new_marker_is_discovered() {
        #[derive(Debug)]
        struct DynamicAndStaticExcludedPolicy {
            excluded: PathBuf,
            controls: StdMutex<Vec<PathBuf>>,
        }
        impl PathPolicy for DynamicAndStaticExcludedPolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                self.can_descend(path)
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!path.starts_with(&self.excluded))
            }
            fn control_paths(&self) -> Vec<PathBuf> {
                self.controls.lock().expect("controls").clone()
            }
            fn invalidate(&self) -> Result<(), HostError> {
                self.controls.lock().expect("controls").clear();
                Ok(())
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().to_path_buf();
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).expect("excluded directory");
        let spec = test_root(&root, root.join(".rules"));
        let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(blocked);
        let result = normalize_event(&spec, false, &event).expect("excluded creation");
        assert!(result.changes.is_empty());
        assert!(!result.refresh_registration);

        // Moving in a directory that already contains a marker must still refresh
        // so non-recursive backends register its marker directory watch.
        let nested = root.join("nested");
        let marker = nested.join(".git");
        fs::create_dir_all(&marker).expect("nested repo");
        let policy = Arc::new(MarkerPolicy {
            directory: nested.clone(),
            marker: marker.clone(),
            controls: StdMutex::new(Vec::new()),
        });
        let marker_spec = RootSpec::new(root.clone(), policy);
        let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(nested);
        let result = normalize_event(&marker_spec, false, &event).expect("nested repo");
        assert!(result.changes.is_empty());
        assert!(result.refresh_registration);

        // Even when a dynamic control was previously recorded and cleared by
        // `invalidate()`, creating an unrelated excluded directory must not refresh.
        let unrelated = root.join("other-excluded");
        fs::create_dir(&unrelated).expect("other excluded");
        let dynamic_policy = Arc::new(DynamicAndStaticExcludedPolicy {
            excluded: unrelated.clone(),
            controls: StdMutex::new(vec![marker]),
        });
        let dynamic_spec = RootSpec::new(root, dynamic_policy);
        let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(unrelated);
        let result = normalize_event(&dynamic_spec, false, &event).expect("unrelated excluded");
        assert!(result.changes.is_empty());
        assert!(!result.refresh_registration);
    }

    #[test]
    fn unrelated_refresh_rescans_directory_that_dynamically_became_excluded() {
        #[derive(Debug)]
        struct TogglePolicy {
            target: PathBuf,
            excluded: AtomicBool,
        }
        impl PathPolicy for TogglePolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                self.can_descend(path)
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!(self.excluded.load(Ordering::Acquire) && path.starts_with(&self.target)))
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let cache = root.join("cache");
        fs::create_dir_all(&cache).expect("cache");
        fs::write(cache.join("src.rs"), "fn src() {}").expect("src");
        let policy = Arc::new(TogglePolicy {
            target: cache.clone(),
            excluded: AtomicBool::new(false),
        });
        let spec = RootSpec::new(root.clone(), policy.clone());
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        watcher.refresh(&spec, false, false).expect("initial");

        // Creating an unrelated dir while `cache` flips to excluded must emit
        // RescanDirectory("cache") before the new prefilter drops interior events.
        fs::create_dir(root.join("unrelated")).expect("unrelated");
        policy.excluded.store(true, Ordering::Release);
        let changes = watcher
            .refresh(&spec, false, true)
            .expect("interleaved refresh");
        assert!(changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::from("cache"))));
        assert!(prefilter.should_drop(
            &Event::new(EventKind::Remove(RemoveKind::File)).add_path(cache.join("src.rs"))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn re_including_pruned_dir_and_cached_policy_and_follow_false_controls_converge() {
        #[derive(Debug)]
        struct MidWalkReincludePolicy {
            blocked: PathBuf,
            trigger_dir: PathBuf,
            link_path: PathBuf,
            link_target: PathBuf,
            block_on_disk: Arc<AtomicBool>,
            cached_block: AtomicBool,
            link_created: AtomicBool,
        }
        impl PathPolicy for MidWalkReincludePolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!(self.cached_block.load(Ordering::Acquire) && path.starts_with(&self.blocked)))
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                // Once traversal has already left `lib/` and reaches `z-after`,
                // create `lib/link -> ext` mid-walk to exercise the re-verify pass.
                if path == self.trigger_dir
                    && !self.cached_block.load(Ordering::Acquire)
                    && !self.link_created.swap(true, Ordering::AcqRel)
                {
                    let _ = std::os::unix::fs::symlink(&self.link_target, &self.link_path);
                }
                Ok(!(self.cached_block.load(Ordering::Acquire) && path.starts_with(&self.blocked)))
            }
            fn invalidate(&self) -> Result<(), HostError> {
                self.cached_block.store(
                    self.block_on_disk.load(Ordering::Acquire),
                    Ordering::Release,
                );
                Ok(())
            }
        }

        // 1. F6a + F17: re-including `lib/` creates `lib/link -> ext` AFTER
        // pass 0 has already finished walking `lib/` (inside `can_descend("z-after")`);
        // post-snapshot re-verification must discover and register `ext`.
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let ext = base.join("external-deep");
        fs::create_dir_all(root.join("lib")).expect("lib");
        fs::create_dir_all(root.join("z-after")).expect("z-after");
        fs::create_dir_all(&ext).expect("external");
        let block_on_disk = Arc::new(AtomicBool::new(true));
        let policy = Arc::new(MidWalkReincludePolicy {
            blocked: root.join("lib"),
            trigger_dir: root.join("z-after"),
            link_path: root.join("lib/link"),
            link_target: ext.clone(),
            block_on_disk: Arc::clone(&block_on_disk),
            cached_block: AtomicBool::new(true),
            link_created: AtomicBool::new(false),
        });
        let mut spec = RootSpec::new(root.clone(), policy.clone());
        spec.follow = true;
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        watcher.refresh(&spec, false, false).expect("initial");
        assert!(watcher.pruned_directories.contains(&root.join("lib")));

        block_on_disk.store(false, Ordering::Release);
        policy.invalidate().expect("invalidate");
        let changes = watcher.refresh(&spec, false, true).expect("re-include");
        assert!(
            watcher.registrations.contains_key(&ext),
            "re-verification pass must register external link created after pass 0 left lib/"
        );
        assert!(changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::from("lib"))));
        assert!(!prefilter.should_drop(
            &Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("lib/new.rs"))
        ));

        // 2. F6c: follow=false initial registration re-verifies after root commit
        // so a nested ignore symlink created mid-walk is discovered.
        let tmp2 = tempfile::tempdir().expect("fixture 2");
        let base2 = tmp2.path().canonicalize().expect("canonical 2");
        let root2 = base2.join("workspace");
        let ext_cfg = base2.join("outside-cfg");
        fs::create_dir_all(root2.join("src")).expect("src");
        fs::create_dir_all(&ext_cfg).expect("ext_cfg");
        let rules = ext_cfg.join("rules");
        fs::write(&rules, "ignored.rs\n").expect("rules");
        let rules_hook = rules.clone();
        let link_hook = root2.join("src/.gitignore");
        let created = Arc::new(AtomicBool::new(false));
        let backend2 = RecordingBackend {
            on_commit: Some(Arc::new(move || {
                if !created.swap(true, Ordering::AcqRel) {
                    let _ = std::os::unix::fs::symlink(&rules_hook, &link_hook);
                }
            })),
            ..RecordingBackend::default()
        };
        let spec2 = RootSpec::new(
            root2,
            Arc::new(ImplicitIgnoreTestPolicy {
                use_default_ignores: true,
                explicit_controls: Vec::new(),
            }),
        );
        assert!(!spec2.follow);
        let (mut watcher2, _prefilter2) = recording_recursive_watcher(&spec2, backend2);
        watcher2
            .refresh(&spec2, false, false)
            .expect("follow=false initial converge");
        assert!(
            watcher2.registrations.contains_key(&ext_cfg),
            "follow=false initial refresh must discover mid-walk nested ignore symlinks"
        );
    }

    #[cfg(unix)]
    #[test]
    fn convergence_recheck_invalidates_cached_policy_before_re_walking() {
        #[derive(Debug)]
        struct CachedPolicy {
            blocked: PathBuf,
            block_on_disk: Arc<AtomicBool>,
            cached: AtomicBool,
        }
        impl PathPolicy for CachedPolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                self.can_descend(path)
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!(self.cached.load(Ordering::Acquire) && path.starts_with(&self.blocked)))
            }
            fn invalidate(&self) -> Result<(), HostError> {
                self.cached.store(
                    self.block_on_disk.load(Ordering::Acquire),
                    Ordering::Release,
                );
                Ok(())
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let ext_a = base.join("outside-a");
        let ext_b = base.join("outside-b");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(ext_a.join("child")).expect("ext-a child");
        fs::create_dir_all(&ext_b).expect("ext-b");
        std::os::unix::fs::symlink(&ext_a, root.join("link-a")).expect("link a");
        std::os::unix::fs::symlink(&ext_b, ext_a.join("child/link-b")).expect("link b");

        let block_on_disk = Arc::new(AtomicBool::new(true));
        let flip_on_commit = Arc::clone(&block_on_disk);
        let backend = RecordingBackend {
            on_commit: Some(Arc::new(move || {
                // Unblock child right when ext-a commits; pass 1 must call
                // `policy.invalidate()` to see the unblocked link to ext-b.
                flip_on_commit.store(false, Ordering::Release);
            })),
            ..RecordingBackend::default()
        };
        let policy = Arc::new(CachedPolicy {
            blocked: root.join("link-a/child"),
            block_on_disk,
            cached: AtomicBool::new(true),
        });
        let mut spec = RootSpec::new(root, policy);
        spec.follow = true;
        let (mut watcher, _prefilter) = recording_recursive_watcher(&spec, backend);
        watcher.refresh(&spec, false, false).expect("converge");
        assert!(
            watcher.registrations.contains_key(&ext_b),
            "pass > 0 must invalidate cached policy rules before re-walking"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prefilter_drops_excluded_subtrees_inside_followed_directory_symlinks() {
        #[derive(Debug)]
        struct BlockNodeModulesWithControl(PathBuf);
        impl PathPolicy for BlockNodeModulesWithControl {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!path
                    .components()
                    .any(|component| component.as_os_str() == "node_modules"))
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                self.includes_file(path)
            }
            fn control_paths(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let external = base.join("outside-lib");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(external.join("node_modules/pkg")).expect("ext node_modules");
        fs::create_dir_all(external.join("src")).expect("ext src");
        let external_control = external.join("node_modules/rules");
        fs::write(&external_control, "*.rs\n").expect("external explicit ignore");
        std::os::unix::fs::symlink(&external, root.join("lib")).expect("dir symlink");

        let mut spec = RootSpec::new(
            root.clone(),
            Arc::new(BlockNodeModulesWithControl(external_control.clone())),
        );
        spec.follow = true;
        let plan = recursive_watch_plan(&spec).expect("plan");
        let control_index = ControlPathIndex::from_controls(spec.policy.control_paths());
        let prefilter = RecursivePrefilter::new(&spec);
        prefilter.update_from_plan(&spec, &plan, &control_index);

        // Events inside excluded subtrees of followed external directories must drop.
        assert!(
            prefilter.should_drop(
                &Event::new(EventKind::Create(CreateKind::File))
                    .add_path(external.join("node_modules/pkg/index.js"))
            )
        );
        // An explicit ignore file living inside an excluded external subdir must NOT drop.
        assert!(
            !prefilter.should_drop(
                &Event::new(EventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Content
                )))
                .add_path(external_control)
            ),
            "explicit control path inside followed excluded subdir must bypass pruning"
        );
        // Live files and removals of the external directory itself must be preserved.
        assert!(!prefilter.should_drop(
            &Event::new(EventKind::Create(CreateKind::File)).add_path(external.join("src/live.rs"))
        ));
        assert!(
            !prefilter
                .should_drop(&Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(external))
        );
    }

    #[cfg(unix)]
    #[test]
    fn convergence_exhaustion_returns_retryable_error() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        fs::create_dir_all(&root).expect("root");
        let dirs: Vec<PathBuf> = (0..5)
            .map(|index| {
                let dir = base.join(format!("ext-{index}"));
                fs::create_dir_all(&dir).expect("ext dir");
                dir
            })
            .collect();
        std::os::unix::fs::symlink(&dirs[0], root.join("link-0")).expect("link 0");

        let step = Arc::new(AtomicUsize::new(0));
        let dirs_hook = dirs.clone();
        let backend = RecordingBackend {
            on_commit: Some(Arc::new(move || {
                let current = step.fetch_add(1, Ordering::AcqRel);
                if current + 1 < dirs_hook.len() {
                    let _ = std::os::unix::fs::symlink(
                        &dirs_hook[current + 1],
                        dirs_hook[current].join(format!("link-{}", current + 1)),
                    );
                }
            })),
            ..RecordingBackend::default()
        };
        let mut spec = RootSpec::new(root, Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let (mut watcher, _prefilter) = recording_recursive_watcher(&spec, backend);
        let error = watcher
            .refresh(&spec, false, false)
            .expect_err("exhausted convergence must return retryable error");
        assert!(error.to_string().contains("did not converge"));
        watcher
            .refresh(&spec, false, false)
            .expect("recovery refresh");
        assert!(watcher.registrations.contains_key(&dirs[4]));
    }

    #[test]
    fn unrelated_refresh_keeps_prefilter_active_against_excluded_bursts() {
        #[derive(Debug)]
        struct MidRefreshBurstPolicy {
            excluded: PathBuf,
            trigger: PathBuf,
            burst_file: PathBuf,
            prefilter: StdMutex<Option<RecursivePrefilter>>,
            sender: mpsc::Sender<notify::Result<Event>>,
            overflowed: Arc<AtomicBool>,
            notify: Arc<Notify>,
            armed: AtomicBool,
        }
        impl PathPolicy for MidRefreshBurstPolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!path.starts_with(&self.excluded))
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                if path == self.trigger && self.armed.swap(false, Ordering::AcqRel) {
                    let filter = self.prefilter.lock().expect("filter").clone();
                    for _ in 0..12 {
                        enqueue_event(
                            Ok(Event::new(EventKind::Create(CreateKind::File))
                                .add_path(self.burst_file.clone())),
                            &self.sender,
                            &self.overflowed,
                            &self.notify,
                            filter.as_ref(),
                        );
                    }
                }
                Ok(!path.starts_with(&self.excluded))
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        fs::create_dir_all(root.join("node_modules/pkg")).expect("node_modules");
        fs::create_dir_all(root.join("unrelated")).expect("unrelated");

        let (sender, mut receiver) = mpsc::channel(8);
        let overflowed = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let policy = Arc::new(MidRefreshBurstPolicy {
            excluded: root.join("node_modules"),
            trigger: root.join("unrelated"),
            burst_file: root.join("node_modules/pkg/noise.js"),
            prefilter: StdMutex::new(None),
            sender,
            overflowed: Arc::clone(&overflowed),
            notify,
            armed: AtomicBool::new(false),
        });
        let spec = RootSpec::new(root, policy.clone());
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        *policy.prefilter.lock().expect("set filter") = Some(prefilter);
        watcher.refresh(&spec, false, false).expect("initial");

        policy.armed.store(true, Ordering::Release);
        watcher
            .refresh(&spec, false, true)
            .expect("unrelated refresh");
        assert!(
            !overflowed.load(Ordering::Acquire),
            "unrelated refresh must keep prefiltering active and prevent queue overflow"
        );
        assert!(receiver.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dangling_directory_symlink_emits_delete_prefix_without_bogus_upsert() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let external = base.join("outside-lib");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(&external).expect("external");
        std::os::unix::fs::symlink(&external, root.join("lib")).expect("dir symlink");

        let mut spec = RootSpec::new(root, Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let (mut watcher, _prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        watcher.refresh(&spec, false, false).expect("initial");

        // Remove the external directory while leaving the dangling symlink in place.
        fs::remove_dir_all(&external).expect("remove external target");
        let changes = watcher
            .refresh(&spec, false, true)
            .expect("refresh after dangling");
        assert!(changes.contains(&WorkspaceChange::DeletePrefix(PathBuf::from("lib"))));
        assert!(
            !changes.contains(&WorkspaceChange::Upsert(PathBuf::from("lib"))),
            "dangling directory symlink must not emit bogus Upsert: {changes:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn moving_in_control_ancestor_under_directory_alias_refreshes_and_invalidates_policy() {
        #[derive(Debug)]
        struct AliasControlPolicy {
            excluded_dir: PathBuf,
            control_file: PathBuf,
            blocked_rule_loaded: AtomicBool,
        }
        impl PathPolicy for AliasControlPolicy {
            fn control_paths(&self) -> Vec<PathBuf> {
                vec![self.control_file.clone()]
            }
            fn invalidate(&self) -> Result<(), HostError> {
                let loaded = fs::read_to_string(&self.control_file)
                    .is_ok_and(|text| text.contains("blocked.rs"));
                self.blocked_rule_loaded.store(loaded, Ordering::Release);
                Ok(())
            }
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                if path.starts_with(&self.excluded_dir) {
                    return Ok(false);
                }
                if self.blocked_rule_loaded.load(Ordering::Acquire)
                    && path.file_name().and_then(std::ffi::OsStr::to_str) == Some("blocked.rs")
                {
                    return Ok(false);
                }
                Ok(true)
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!path.starts_with(&self.excluded_dir))
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let outside_a = base.join("outside-a");
        let outside_b = base.join("outside-b");
        let staged_cfg = base.join("staged-cfg");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(outside_a.join("node_modules")).expect("outside-a");
        fs::create_dir_all(&outside_b).expect("outside-b");
        fs::create_dir_all(&staged_cfg).expect("staged-cfg");
        fs::write(outside_b.join("rules"), "blocked.rs\n").expect("rules");
        std::os::unix::fs::symlink(outside_b.join("rules"), staged_cfg.join("rules"))
            .expect("rules link");
        std::os::unix::fs::symlink(&outside_a, root.join("lib")).expect("lib link");

        let control_file = outside_a.join("node_modules/cfg/rules");
        let policy = Arc::new(AliasControlPolicy {
            excluded_dir: root.join("lib/node_modules"),
            control_file,
            blocked_rule_loaded: AtomicBool::new(false),
        });
        let mut spec = RootSpec::new(root.clone(), policy.clone());
        spec.follow = true;
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        watcher.refresh(&spec, false, false).expect("initial");
        assert!(!watcher.registrations.contains_key(&outside_b));

        // Move in the pre-populated `cfg/` directory under the excluded alias subtree.
        let moved_cfg = outside_a.join("node_modules/cfg");
        fs::rename(&staged_cfg, &moved_cfg).expect("move cfg");
        let rename_event =
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To))).add_path(moved_cfg);
        assert!(
            !prefilter.should_drop(&rename_event),
            "prefilter must preserve topology events on control-path ancestors"
        );
        let mut watcher_slot = Some(watcher);
        let changes = process_raw_event(&mut watcher_slot, &spec, false, &rename_event)
            .expect("process rename");
        let watcher = watcher_slot.expect("watcher retained");
        assert!(changes.contains(&WorkspaceChange::Rescan));
        assert!(
            !policy
                .includes_file(&root.join("blocked.rs"))
                .expect("policy reloaded"),
            "moving in control ancestor must invalidate policy so new rules apply"
        );
        assert!(
            watcher.registrations.contains_key(&outside_b),
            "refresh triggered by raw control ancestor must register target directory B"
        );
    }

    #[cfg(unix)]
    #[test]
    fn adding_internal_directory_alias_reverifies_nested_external_symlink_created_mid_refresh() {
        #[derive(Debug)]
        struct MidRefreshNestedLinkPolicy {
            excluded: PathBuf,
            trigger: PathBuf,
            link_path: PathBuf,
            link_target: PathBuf,
            prefilter: StdMutex<Option<RecursivePrefilter>>,
            raw_dropped: AtomicBool,
            armed: AtomicBool,
        }
        impl PathPolicy for MidRefreshNestedLinkPolicy {
            fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
                Ok(!path.starts_with(&self.excluded))
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                if path == self.trigger && self.armed.swap(false, Ordering::AcqRel) {
                    std::os::unix::fs::symlink(&self.link_target, &self.link_path)
                        .expect("create nested link mid-refresh");
                    let raw_event = Event::new(EventKind::Create(CreateKind::Any))
                        .add_path(self.link_path.clone());
                    let dropped = self
                        .prefilter
                        .lock()
                        .expect("prefilter")
                        .as_ref()
                        .expect("installed")
                        .should_drop(&raw_event);
                    self.raw_dropped.store(dropped, Ordering::Release);
                }
                Ok(!path.starts_with(&self.excluded))
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let outside_b = base.join("outside-b");
        fs::create_dir_all(root.join("node_modules/pkg")).expect("pkg");
        fs::create_dir_all(root.join("z-after")).expect("z-after");
        fs::create_dir_all(&outside_b).expect("outside-b");

        let policy = Arc::new(MidRefreshNestedLinkPolicy {
            excluded: root.join("node_modules"),
            trigger: root.join("z-after"),
            link_path: root.join("node_modules/pkg/link"),
            link_target: outside_b.clone(),
            prefilter: StdMutex::new(None),
            raw_dropped: AtomicBool::new(false),
            armed: AtomicBool::new(false),
        });
        let mut spec = RootSpec::new(root.clone(), policy.clone());
        spec.follow = true;
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        *policy.prefilter.lock().expect("set filter") = Some(prefilter);
        watcher.refresh(&spec, false, false).expect("initial");

        // Add internal directory alias `lib -> node_modules/pkg` and create a
        // nested external symlink under `node_modules/pkg` mid-refresh before
        // the new prefilter snapshot publishes.
        std::os::unix::fs::symlink(root.join("node_modules/pkg"), root.join("lib"))
            .expect("internal alias");
        policy.armed.store(true, Ordering::Release);
        watcher
            .refresh(&spec, false, true)
            .expect("refresh converges");
        assert!(
            policy.raw_dropped.load(Ordering::Acquire),
            "old snapshot dropped raw physical event under node_modules/pkg"
        );
        assert_eq!(
            watcher
                .registrations
                .get(&outside_b)
                .map(|registration| registration.mode),
            Some(RecursiveMode::Recursive),
            "directory alias addition must trigger re-verification and monitor outside-b"
        );
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct MidRefreshControlEditPolicy {
        excluded: PathBuf,
        gitignore_link: PathBuf,
        rules_target: PathBuf,
        child_dir: PathBuf,
        trigger: PathBuf,
        prefilter: StdMutex<Option<RecursivePrefilter>>,
        cached_ignores_child: StdMutex<Option<bool>>,
        raw_dropped: AtomicBool,
        armed: AtomicBool,
    }

    #[cfg(unix)]
    impl MidRefreshControlEditPolicy {
        fn ignores_child(&self) -> bool {
            let mut cached = self.cached_ignores_child.lock().expect("cache");
            *cached.get_or_insert_with(|| {
                fs::read_to_string(&self.gitignore_link)
                    .is_ok_and(|content| content.contains("child/"))
            })
        }
    }

    #[cfg(unix)]
    impl PathPolicy for MidRefreshControlEditPolicy {
        fn is_implicit_control_file(&self, path: &Path) -> bool {
            path == self.gitignore_link
        }
        fn invalidate(&self) -> Result<(), HostError> {
            *self.cached_ignores_child.lock().expect("cache") = None;
            Ok(())
        }
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            if path.starts_with(&self.excluded) {
                return Ok(false);
            }
            if path.starts_with(&self.child_dir) && self.ignores_child() {
                return Ok(false);
            }
            Ok(true)
        }
        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            if path == self.trigger && self.armed.swap(false, Ordering::AcqRel) {
                fs::write(&self.rules_target, "").expect("clear rules mid-refresh");
                let edit = Event::new(EventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Content,
                )))
                .add_path(self.rules_target.clone());
                let dropped = self
                    .prefilter
                    .lock()
                    .expect("prefilter")
                    .as_ref()
                    .expect("installed")
                    .should_drop(&edit);
                self.raw_dropped.store(dropped, Ordering::Release);
            }
            if path.starts_with(&self.excluded) {
                return Ok(false);
            }
            if path.starts_with(&self.child_dir) && self.ignores_child() {
                return Ok(false);
            }
            Ok(true)
        }
    }

    #[cfg(unix)]
    #[test]
    fn newly_discovered_control_file_alias_in_excluded_dir_reverifies_mid_refresh_edit() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        fs::create_dir_all(root.join("node_modules")).expect("node_modules");
        fs::create_dir_all(root.join("src/child")).expect("src/child");
        fs::create_dir_all(root.join("z-after")).expect("z-after");
        let rules_target = root.join("node_modules/rules");
        fs::write(&rules_target, "child/\n").expect("rules");

        let policy = Arc::new(MidRefreshControlEditPolicy {
            excluded: root.join("node_modules"),
            gitignore_link: root.join("src/.gitignore"),
            rules_target: rules_target.clone(),
            child_dir: root.join("src/child"),
            trigger: root.join("z-after"),
            prefilter: StdMutex::new(None),
            cached_ignores_child: StdMutex::new(None),
            raw_dropped: AtomicBool::new(false),
            armed: AtomicBool::new(false),
        });
        let spec = RootSpec::new(root.clone(), policy.clone());
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        *policy.prefilter.lock().expect("set filter") = Some(prefilter.clone());
        watcher.refresh(&spec, false, false).expect("initial");

        // Point `src/.gitignore` at `node_modules/rules` (which initially prunes
        // `src/child`), then clear `rules` while pass 0 is walking `z-after`.
        std::os::unix::fs::symlink(&rules_target, root.join("src/.gitignore"))
            .expect("gitignore symlink");
        policy.invalidate().expect("invalidate");
        policy.armed.store(true, Ordering::Release);
        watcher
            .refresh(&spec, false, true)
            .expect("refresh converges");

        assert!(
            policy.raw_dropped.load(Ordering::Acquire),
            "old snapshot dropped modification to newly linked control target"
        );
        let live_event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(root.join("src/child/live.rs"));
        assert!(
            !prefilter.should_drop(&live_event),
            "re-verification must un-prune src/child after control target cleared"
        );
        assert!(
            policy
                .includes_file(&root.join("src/child/live.rs"))
                .expect("fresh policy"),
            "policy cache must reflect cleared control target"
        );
    }

    #[test]
    fn replaced_excluded_directory_with_file_does_not_overwrite_upsert_with_rescan_directory() {
        #[derive(Debug)]
        struct DirOnlyTmpPolicy {
            tmp: PathBuf,
        }
        impl PathPolicy for DirOnlyTmpPolicy {
            fn includes_file(&self, _path: &Path) -> Result<bool, HostError> {
                Ok(true)
            }
            fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
                Ok(path != self.tmp)
            }
        }

        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        fs::create_dir_all(root.join("tmp")).expect("tmp dir");
        fs::create_dir_all(root.join("unrelated")).expect("unrelated");

        let spec = RootSpec::new(
            root.clone(),
            Arc::new(DirOnlyTmpPolicy {
                tmp: root.join("tmp"),
            }),
        );
        let (mut watcher, _prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        watcher.refresh(&spec, false, false).expect("initial");
        assert!(watcher.pruned_directories.contains(&root.join("tmp")));

        // Replace excluded directory `tmp/` with a regular file `tmp`.
        fs::remove_dir_all(root.join("tmp")).expect("remove tmp dir");
        fs::write(root.join("tmp"), "regular file\n").expect("create tmp file");
        let refresh_changes = watcher
            .refresh(&spec, false, true)
            .expect("refresh after file replacement");

        let mut batch = ChangeSet::new(64);
        batch.add(WorkspaceChange::DeletePrefix(PathBuf::from("tmp")));
        batch.add(WorkspaceChange::Upsert(PathBuf::from("tmp")));
        batch.add(WorkspaceChange::RescanDirectory(PathBuf::from("unrelated")));
        for change in refresh_changes {
            batch.add(change);
        }
        let emitted = batch.take_batch().changes;
        assert!(
            emitted.contains(&WorkspaceChange::Upsert(PathBuf::from("tmp"))),
            "replacing excluded dir with regular file must preserve Upsert: {emitted:?}"
        );
        assert!(
            !emitted.contains(&WorkspaceChange::RescanDirectory(PathBuf::from("tmp"))),
            "regular file must not be misclassified as a re-included directory: {emitted:?}"
        );
    }

    #[derive(Debug)]
    struct MidRefreshControlDirPolicy {
        control_file: PathBuf,
        child_dir: PathBuf,
        trigger: PathBuf,
        cached_ignores_child: StdMutex<Option<bool>>,
        armed: AtomicBool,
    }

    impl MidRefreshControlDirPolicy {
        fn ignores_child(&self) -> bool {
            let mut cached = self.cached_ignores_child.lock().expect("cache");
            *cached.get_or_insert_with(|| {
                fs::read_to_string(&self.control_file)
                    .is_ok_and(|content| content.contains("src/child/"))
            })
        }
    }

    impl PathPolicy for MidRefreshControlDirPolicy {
        fn control_paths(&self) -> Vec<PathBuf> {
            vec![self.control_file.clone()]
        }

        fn invalidate(&self) -> Result<(), HostError> {
            *self.cached_ignores_child.lock().expect("cache") = None;
            Ok(())
        }

        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!(path.starts_with(&self.child_dir) && self.ignores_child()))
        }

        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            if path == self.trigger && self.armed.swap(false, Ordering::AcqRel) {
                fs::write(&self.control_file, "").expect("empty rules mid-refresh");
            }
            Ok(!(path.starts_with(&self.child_dir) && self.ignores_child()))
        }
    }

    #[test]
    fn adding_non_recursive_control_directory_reverifies_mid_refresh_rule_edit() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let outside_a = base.join("outside-a");
        let staged_cfg = base.join("staged-cfg");
        fs::create_dir_all(root.join("src/child")).expect("src/child");
        fs::create_dir_all(root.join("z-after")).expect("z-after");
        fs::create_dir_all(&outside_a).expect("outside-a");
        fs::create_dir_all(&staged_cfg).expect("staged-cfg");
        fs::write(staged_cfg.join("rules"), "src/child/\n").expect("staged rules");

        let cfg_dir = outside_a.join("cfg");
        let control_file = cfg_dir.join("rules");
        let policy = Arc::new(MidRefreshControlDirPolicy {
            control_file,
            child_dir: root.join("src/child"),
            trigger: root.join("z-after"),
            cached_ignores_child: StdMutex::new(None),
            armed: AtomicBool::new(false),
        });
        let spec = RootSpec::new(root.clone(), policy.clone());
        let (mut watcher, prefilter) =
            recording_recursive_watcher(&spec, RecordingBackend::default());
        watcher.refresh(&spec, false, false).expect("initial");
        assert!(watcher.registrations.contains_key(&outside_a));
        assert!(!watcher.registrations.contains_key(&cfg_dir));

        // Move in pre-populated `cfg/` containing `rules`, then clear `rules`
        // while pass 0 is walking `z-after` before `cfg/` is watched.
        fs::rename(&staged_cfg, &cfg_dir).expect("move cfg");
        policy.armed.store(true, Ordering::Release);
        let move_event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(cfg_dir.clone());
        let mut watcher_slot = Some(watcher);
        let changes = process_raw_event(&mut watcher_slot, &spec, false, &move_event)
            .expect("process control dir move");
        let watcher = watcher_slot.expect("watcher retained");

        assert!(watcher.registrations.contains_key(&cfg_dir));
        assert!(changes.contains(&WorkspaceChange::Rescan));
        assert!(
            policy
                .includes_file(&root.join("src/child/live.rs"))
                .expect("fresh policy"),
            "policy cache must reload rules edited before non-recursive control watch started"
        );
        let live_event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(root.join("src/child/live.rs"));
        assert!(
            !prefilter.should_drop(&live_event),
            "re-verification must un-prune src/child so future events are not dropped"
        );
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct ManyControlsPolicy {
        controls: Vec<PathBuf>,
        explicit_control: PathBuf,
    }

    #[cfg(unix)]
    impl PathPolicy for ManyControlsPolicy {
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            Ok(path.extension().and_then(std::ffi::OsStr::to_str) == Some("rs"))
        }

        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!path.join(".git").exists())
        }

        fn control_file_changed(&self, path: &Path) -> Result<Option<PathBuf>, HostError> {
            if path == self.explicit_control {
                return Ok(Some(PathBuf::new()));
            }
            Ok(None)
        }

        fn control_paths(&self) -> Vec<PathBuf> {
            self.controls.clone()
        }
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_events_reuse_cached_control_index_without_canonicalizing_control_paths() {
        let temporary = tempfile::tempdir().expect("fixture");
        let base = temporary.path().canonicalize().expect("canonical");
        let root = base.join("workspace");
        let v1 = base.join("outside-v1");
        let v2 = base.join("outside-v2");
        fs::create_dir_all(root.join("src")).expect("src");
        fs::create_dir_all(&v1).expect("v1");
        fs::create_dir_all(&v2).expect("v2");
        fs::write(v1.join("rules"), "").expect("v1 rules");
        fs::write(v2.join("rules"), "").expect("v2 rules");
        let link = base.join("outside-link");
        std::os::unix::fs::symlink(&v1, &link).expect("link v1");
        let explicit_control = link.join("rules");

        let mut controls = vec![explicit_control.clone()];
        for index in 0..128 {
            let repo = root.join(format!("nested-{index:03}"));
            let marker = repo.join(".git");
            fs::create_dir_all(&marker).expect("nested repo");
            controls.push(marker);
        }
        let source = root.join("src/live.rs");
        fs::write(&source, "fn live() {}\n").expect("source");

        let spec = RootSpec::new(
            root.clone(),
            Arc::new(ManyControlsPolicy {
                controls,
                explicit_control,
            }),
        );

        for recursive in [true, false] {
            reset_resolve_missing_path_calls();
            let mut watcher = if recursive {
                recording_recursive_watcher(&spec, RecordingBackend::default()).0
            } else {
                recording_non_recursive_watcher(RecordingBackend::default())
            };
            watcher.refresh(&spec, false, false).expect("initial");
            assert!(
                resolve_missing_path_calls() > 0,
                "initial refresh should resolve control paths into cache"
            );

            reset_resolve_missing_path_calls();
            let mut watcher_slot = Some(watcher);
            for _ in 0..32 {
                let edit = Event::new(EventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Content,
                )))
                .add_path(source.clone());
                let changes =
                    process_raw_event(&mut watcher_slot, &spec, false, &edit).expect("edit");
                assert_eq!(changes, vec![WorkspaceChange::Upsert("src/live.rs".into())]);
            }
            let removed = Event::new(EventKind::Remove(RemoveKind::File))
                .add_path(root.join("src/deleted.rs"));
            let changes =
                process_raw_event(&mut watcher_slot, &spec, false, &removed).expect("remove");
            assert_eq!(
                changes,
                vec![WorkspaceChange::Delete("src/deleted.rs".into())]
            );
            assert_eq!(
                resolve_missing_path_calls(),
                0,
                "ordinary events must not call resolve_missing_path (recursive={recursive})"
            );

            // Physical path edits to a cached control target still trigger rescans.
            let target_edit = Event::new(EventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Content,
            )))
            .add_path(v1.join("rules"));
            let changes = process_raw_event(&mut watcher_slot, &spec, false, &target_edit)
                .expect("control edit");
            assert!(changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::new())));

            // Retargeting a control ancestor refreshes the cached index to v2.
            fs::remove_file(&link).expect("remove old link");
            std::os::unix::fs::symlink(&v2, &link).expect("link v2");
            let retarget = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(link.clone());
            let changes = process_raw_event(&mut watcher_slot, &spec, false, &retarget)
                .expect("retarget ancestor");
            assert!(changes.contains(&WorkspaceChange::Rescan));

            let v2_edit = Event::new(EventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Content,
            )))
            .add_path(v2.join("rules"));
            let changes = process_raw_event(&mut watcher_slot, &spec, false, &v2_edit)
                .expect("v2 control edit");
            assert!(changes.contains(&WorkspaceChange::RescanDirectory(PathBuf::new())));

            // Restore link -> v1 for the next loop iteration.
            fs::remove_file(&link).expect("remove v2 link");
            std::os::unix::fs::symlink(&v1, &link).expect("restore link v1");
        }
    }

    mod flush;
}
