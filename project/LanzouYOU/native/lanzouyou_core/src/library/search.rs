use std::{
    collections::{HashMap, HashSet, VecDeque},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use once_cell::sync::Lazy;
use serde::Serialize;

#[path = "search_journal.rs"]
mod search_journal;

pub(crate) const MAX_SEARCH_RESULTS: usize = 50_000;
const MAX_LIBRARY_SOURCES: usize = 4_096;
const DIRECTORY_PAGE_SIZE: usize = 50;

const SEARCH_NETWORK_BUDGET: Duration = Duration::from_secs(12);
const MAX_INCREMENTAL_SEARCHES: usize = 128;

#[cfg(test)]
type SearchOneSuccess = (String, String, Vec<LibraryItem>);
#[cfg(test)]
type SearchOneError = (String, String, Vec<LibraryItem>, CoreError);
#[cfg(test)]
type SearchOneResult = Result<SearchOneSuccess, SearchOneError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchPhase {
    Api,
    Directory,
}

#[derive(Clone)]
struct SearchPhaseJob {
    source_index: usize,
    source: LibrarySource,
    phase: SearchPhase,
}

struct SearchPhaseResult {
    source_index: usize,
    phase: SearchPhase,
    source_id: String,
    fallback_title: String,
    title: Option<String>,
    items: Vec<LibraryItem>,
    error: Option<CoreError>,
}

/// Warm index rows for every source, already published once in global rank
/// order. Each source keeps its own slice so the final merge sees the same
/// cache-first result set without re-publishing.
struct WarmIndexBatch {
    by_source: Vec<Option<search_index::SearchIndexSnapshot>>,
}

/// Keep one best owner per URL while collecting at most the supported result
/// count. The winning row's original position breaks equal-rank ties.
#[derive(Default)]
struct RankedSearchItems {
    positions: HashMap<String, usize>,
    rows: Vec<(usize, LibraryItem)>,
    next_position: usize,
}

fn search_rank(item: &LibraryItem) -> (u8, i32, u32) {
    if item.indexed {
        let (rank, depth) = item.sort_key();
        (0, rank, depth)
    } else {
        (1, 0, 0)
    }
}

impl RankedSearchItems {
    fn insert(&mut self, item: LibraryItem, policy: &SecurityPolicy) -> CoreResult<()> {
        let position = self.next_position;
        self.next_position += 1;
        let key = search_item_key(&item, policy);
        if let Some(&index) = self.positions.get(&key) {
            if search_rank(&item) < search_rank(&self.rows[index].1) {
                self.rows[index] = (position, item);
            }
        } else {
            if self.rows.len() == MAX_SEARCH_RESULTS {
                return Err(CoreError::remote("搜索结果超过 50000 条，停止收集", false));
            }
            self.positions.insert(key, self.rows.len());
            self.rows.push((position, item));
        }
        Ok(())
    }

    /// Static index rows only fill gaps: a warm cache or live network row for
    /// the same URL keeps its identity and rank.
    fn insert_if_absent(
        &mut self,
        item: LibraryItem,
        policy: &SecurityPolicy,
    ) -> CoreResult<()> {
        let key = search_item_key(&item, policy);
        if self.positions.contains_key(&key) {
            return Ok(());
        }
        if self.rows.len() == MAX_SEARCH_RESULTS {
            return Err(CoreError::remote("搜索结果超过 50000 条，停止收集", false));
        }
        let position = self.next_position;
        self.next_position += 1;
        self.positions.insert(key, self.rows.len());
        self.rows.push((position, item));
        Ok(())
    }

    fn finish(mut self) -> Vec<LibraryItem> {
        self.rows
            .sort_by_key(|(position, item)| (search_rank(item), *position));
        self.rows.into_iter().map(|(_, item)| item).collect()
    }
}

struct SourcePublicationProgress {
    title: String,
    item_keys: HashSet<String>,
    api_error: Option<CoreError>,
    directory_error: Option<CoreError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseScheduleState {
    Pending,
    Queued,
    Submitted,
    InFlight,
    Done,
}

struct SourceScheduleEntry {
    active: bool,
    activated_at: Instant,
    phases: [PhaseScheduleState; 2],
}

impl SourceScheduleEntry {
    fn new() -> Self {
        Self {
            active: false,
            activated_at: Instant::now(),
            phases: [PhaseScheduleState::Pending; 2],
        }
    }

    fn complete(&self) -> bool {
        self.phases
            .iter()
            .all(|phase| *phase == PhaseScheduleState::Done)
    }
}

struct SourceSchedule {
    entries: Vec<SourceScheduleEntry>,
    waiting: VecDeque<usize>,
    ready: VecDeque<(usize, SearchPhase)>,
    active_sources: usize,
    active_capacity: usize,
    target_active_sources: usize,
    started_at: Instant,
    completed_sources: usize,
    completed_phases: usize,
    failed_phases: usize,
    directory_successes: usize,
    finished: bool,
}

impl SourceSchedule {
    fn new(source_count: usize, max_active_sources: usize) -> Self {
        let capacity = max_active_sources.clamp(1, source_count.max(1));
        let mut schedule = Self {
            entries: (0..source_count)
                .map(|_| SourceScheduleEntry::new())
                .collect(),
            waiting: (0..source_count).collect(),
            ready: VecDeque::new(),
            active_sources: 0,
            active_capacity: capacity,
            target_active_sources: 1,
            started_at: Instant::now(),
            completed_sources: 0,
            completed_phases: 0,
            failed_phases: 0,
            directory_successes: 0,
            finished: false,
        };
        schedule.refill_active();
        schedule
    }

    fn planned_active_target(&self) -> usize {
        self.planned_active_target_for_processors(crate::parallelism::device_parallelism())
    }

    fn planned_active_target_for_processors(&self, processors: usize) -> usize {
        let capacity = self.active_capacity.max(1).min(self.entries.len().max(1));

        let processors = processors.max(1);
        let elapsed = self.started_at.elapsed();
        let elapsed_millis = elapsed.as_millis().max(1) as f64;
        let has_directory_signal = self.directory_successes > 0;
        let network_discovery = if has_directory_signal {
            capacity as f64
        } else {
            (capacity as f64).sqrt()
        };
        let mut discovery_width = ((processors as f64) * network_discovery).sqrt();
        if has_directory_signal {
            discovery_width += (processors as f64).sqrt() + (capacity as f64).sqrt();
        }
        let device_warmup = (discovery_width.ceil() as usize).clamp(1, capacity);
        if elapsed < Duration::from_millis(350) {
            return device_warmup;
        }
        let observed = self
            .completed_sources
            .saturating_add(self.failed_phases / 2);
        let backlog = self.entries.len().saturating_sub(self.completed_sources);
        let fail_ratio = self.failed_phases as f64 / self.completed_phases.max(1) as f64;
        let health = 1.0 / (1.0 + fail_ratio.min(1.0) * 1.6);
        let backlog_explore = ((backlog.min(capacity) as f64) * health).ceil().max(1.0) as usize;
        if observed == 0 {
            return backlog_explore
                .max((device_warmup / 2).max(2))
                .min(capacity);
        }
        let per_second = observed as f64 * 1_000.0 / elapsed_millis;
        let directory_signal = if has_directory_signal { 1.18 } else { 0.82 };
        let latency_window = elapsed.as_secs_f64().clamp(0.55, 1.45);
        let throughput_target =
            (per_second * latency_window * directory_signal * health).ceil() as usize;
        let mut target = backlog_explore.max(throughput_target);
        if has_directory_signal {
            target = target.max(((device_warmup as f64) * 0.75).ceil() as usize);
        }
        target.clamp(1, capacity)
    }

    fn refresh_active_target(&mut self) {
        self.target_active_sources = self.planned_active_target();
    }

    fn phase_index(phase: SearchPhase) -> usize {
        match phase {
            SearchPhase::Api => 0,
            SearchPhase::Directory => 1,
        }
    }

    fn queue_pending_phases(&mut self, source_index: usize) {
        for phase in [SearchPhase::Api, SearchPhase::Directory] {
            let phase_index = Self::phase_index(phase);
            if self.entries[source_index].phases[phase_index] == PhaseScheduleState::Pending {
                self.entries[source_index].phases[phase_index] = PhaseScheduleState::Queued;
                self.ready.push_back((source_index, phase));
            }
        }
    }

    fn refill_active(&mut self) {
        self.refresh_active_target();
        while self.active_sources < self.target_active_sources {
            let Some(source_index) = self.waiting.pop_front() else {
                break;
            };
            if self.entries[source_index].complete() || self.entries[source_index].active {
                continue;
            }
            self.entries[source_index].active = true;
            self.entries[source_index].activated_at = Instant::now();
            self.active_sources += 1;
            self.queue_pending_phases(source_index);
        }
    }

    fn take_ready_for_submission(&mut self) -> Option<(usize, SearchPhase)> {
        while let Some((source_index, phase)) = self.ready.pop_front() {
            let phase_index = Self::phase_index(phase);
            if self.entries[source_index].active
                && self.entries[source_index].phases[phase_index] == PhaseScheduleState::Queued
            {
                self.entries[source_index].phases[phase_index] = PhaseScheduleState::Submitted;
                return Some((source_index, phase));
            }
        }
        None
    }

    fn start_submitted_phase(&mut self, source_index: usize, phase: SearchPhase) -> bool {
        let Some(entry) = self.entries.get_mut(source_index) else {
            return false;
        };
        let phase_index = Self::phase_index(phase);
        if self.finished
            || !entry.active
            || entry.phases[phase_index] != PhaseScheduleState::Submitted
        {
            if entry.phases[phase_index] == PhaseScheduleState::Submitted {
                entry.phases[phase_index] = PhaseScheduleState::Pending;
            }
            return false;
        }
        entry.phases[phase_index] = PhaseScheduleState::InFlight;
        true
    }

    fn complete_phase(
        &mut self,
        source_index: usize,
        phase: SearchPhase,
        failed: bool,
        item_count: usize,
    ) -> CoreResult<bool> {
        let source_complete = {
            let Some(entry) = self.entries.get_mut(source_index) else {
                return Err(CoreError::new(
                    "internal_error",
                    "软件源调度索引无效",
                    false,
                ));
            };
            let phase_index = Self::phase_index(phase);
            if entry.phases[phase_index] != PhaseScheduleState::InFlight {
                return Err(CoreError::new(
                    "internal_error",
                    "软件源调度阶段状态无效",
                    false,
                ));
            }
            entry.phases[phase_index] = PhaseScheduleState::Done;
            entry.complete()
        };
        self.completed_phases = self.completed_phases.saturating_add(1);
        if failed {
            self.failed_phases = self.failed_phases.saturating_add(1);
        }
        if phase == SearchPhase::Directory && !failed && item_count > 0 {
            self.directory_successes = self.directory_successes.saturating_add(1);
        }
        if source_complete {
            self.completed_sources = self.completed_sources.saturating_add(1);
            if self.entries[source_index].active {
                self.entries[source_index].active = false;
                self.active_sources = self.active_sources.saturating_sub(1);
            }
        }
        self.refill_active();
        Ok(source_complete)
    }

    fn rotate_due(&mut self, delay: Duration, now: Instant) -> usize {
        if delay.is_zero() || self.waiting.is_empty() {
            return 0;
        }
        let due = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                (entry.active && now.saturating_duration_since(entry.activated_at) >= delay)
                    .then_some(index)
            })
            .collect::<Vec<_>>();
        let mut rotated = 0usize;
        for source_index in due {
            if self.waiting.is_empty() {
                break;
            }
            self.ready.retain(|(index, _)| *index != source_index);
            let entry = &mut self.entries[source_index];
            if !entry.active || entry.complete() {
                continue;
            }
            entry.active = false;
            for phase in &mut entry.phases {
                if matches!(
                    phase,
                    PhaseScheduleState::Queued | PhaseScheduleState::Submitted
                ) {
                    *phase = PhaseScheduleState::Pending;
                }
            }
            self.active_sources = self.active_sources.saturating_sub(1);
            self.waiting.push_back(source_index);
            rotated += 1;
            self.refill_active();
        }
        rotated
    }

    fn next_rotation_deadline(&self, delay: Duration) -> Option<Instant> {
        (!delay.is_zero() && !self.waiting.is_empty()).then(|| {
            self.entries
                .iter()
                .filter(|entry| entry.active)
                .map(|entry| entry.activated_at + delay)
                .min()
                .unwrap_or_else(Instant::now)
        })
    }
}

type GlobalSearchTask = Box<dyn FnOnce() + Send + 'static>;

struct GlobalSearchExecutor {
    sender: std::sync::mpsc::Sender<GlobalSearchTask>,
    worker_count: usize,
}

impl GlobalSearchExecutor {
    fn new(device_capacity: usize) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel::<GlobalSearchTask>();
        let receiver = Arc::new(Mutex::new(receiver));
        let worker_count = device_capacity.min(crate::parallelism::MAX_SEARCH_WORKERS);
        for worker_index in 0..worker_count {
            let receiver = receiver.clone();
            thread::Builder::new()
                .name(format!("lanzou-search-{worker_index}"))
                .spawn(move || loop {
                    let task = receiver
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv();
                    match task {
                        Ok(task) => task(),
                        Err(_) => break,
                    }
                })
                .expect("the bounded Lanzou search worker can start");
        }
        Self {
            sender,
            worker_count,
        }
    }

    fn worker_count(&self) -> usize {
        self.worker_count
    }

    fn submit(&self, task: GlobalSearchTask) -> CoreResult<()> {
        self.sender
            .send(task)
            .map_err(|_| CoreError::new("internal_error", "全局软件源搜索执行器已停止", false))
    }
}

static GLOBAL_SEARCH_EXECUTOR: Lazy<GlobalSearchExecutor> =
    Lazy::new(|| GlobalSearchExecutor::new(crate::parallelism::search_workers(usize::MAX)));

struct SharedSourceSchedule {
    state: Mutex<SourceSchedule>,
}

enum SearchPhaseMessage {
    Completed(SearchPhaseResult),
    Skipped,
}

type SearchPhaseRunner = Arc<dyn Fn(SearchPhaseJob) -> SearchPhaseResult + Send + Sync + 'static>;

fn panic_phase_result(job: &SearchPhaseJob) -> SearchPhaseResult {
    SearchPhaseResult {
        source_index: job.source_index,
        phase: job.phase,
        source_id: job.source.source_id.clone(),
        fallback_title: source_fallback_title(&job.source),
        title: None,
        items: Vec::new(),
        error: Some(CoreError::new(
            "internal_error",
            "软件源搜索线程异常退出",
            false,
        )),
    }
}

fn submit_ready_phases(
    shared: &Arc<SharedSourceSchedule>,
    sources: &Arc<Vec<LibrarySource>>,
    sender: &std::sync::mpsc::Sender<SearchPhaseMessage>,
    runner: &SearchPhaseRunner,
    operation: Option<&OperationHandle>,
    available_admissions: usize,
) -> CoreResult<usize> {
    let mut submitted = 0usize;
    while submitted < available_admissions {
        if !operation.map_or(Ok(true), OperationHandle::admits_new_work)? {
            break;
        }
        let ready = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_ready_for_submission();
        let Some((source_index, phase)) = ready else {
            break;
        };
        let source = sources
            .get(source_index)
            .cloned()
            .ok_or_else(|| CoreError::new("internal_error", "软件源调度来源索引无效", false))?;
        let job = SearchPhaseJob {
            source_index,
            source,
            phase,
        };
        let task_shared = shared.clone();
        let task_sender = sender.clone();
        let task_runner = runner.clone();
        GLOBAL_SEARCH_EXECUTOR.submit(Box::new(move || {
            let should_run = task_shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .start_submitted_phase(job.source_index, job.phase);
            if !should_run {
                let _ = task_sender.send(SearchPhaseMessage::Skipped);
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(|| task_runner(job.clone())))
                .unwrap_or_else(|_| panic_phase_result(&job));
            let _ = task_sender.send(SearchPhaseMessage::Completed(result));
        }))?;
        submitted += 1;
    }
    Ok(submitted)
}

fn run_search_phase_jobs<O>(
    sources: &[LibrarySource],
    max_active_sources: usize,
    rotation_delay: Duration,
    operation: Option<&OperationHandle>,
    runner: SearchPhaseRunner,
    mut observe: O,
) -> CoreResult<Vec<SearchPhaseResult>>
where
    O: FnMut(&SearchPhaseResult, bool) -> CoreResult<()>,
{
    check_cancelled(operation)?;
    let result_count = sources.len().saturating_mul(2);
    let sources = Arc::new(sources.to_vec());
    let shared = Arc::new(SharedSourceSchedule {
        state: Mutex::new(SourceSchedule::new(sources.len(), max_active_sources)),
    });
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut outstanding = submit_ready_phases(
        &shared,
        &sources,
        &sender,
        &runner,
        operation,
        GLOBAL_SEARCH_EXECUTOR.worker_count(),
    )?;
    let mut slots = std::iter::repeat_with(|| None)
        .take(result_count)
        .collect::<Vec<Option<SearchPhaseResult>>>();
    let mut received = 0usize;
    while received < result_count {
        if let Err(error) = check_cancelled(operation) {
            shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finished = true;
            return Err(error);
        }
        let wait = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_rotation_deadline(rotation_delay)
            .map(|deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20))
            })
            .unwrap_or(Duration::from_millis(20));
        match receiver.recv_timeout(wait) {
            Ok(SearchPhaseMessage::Completed(result)) => {
                outstanding = outstanding.saturating_sub(1);
                let slot_index = result
                    .source_index
                    .saturating_mul(2)
                    .saturating_add(SourceSchedule::phase_index(result.phase));
                if slot_index >= result_count || slots[slot_index].is_some() {
                    return Err(CoreError::new(
                        "internal_error",
                        "软件源搜索阶段结果顺序无效",
                        false,
                    ));
                }
                let source_complete = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .complete_phase(
                        result.source_index,
                        result.phase,
                        result.error.is_some(),
                        result.items.len(),
                    )?;
                if let Err(error) = observe(&result, source_complete) {
                    shared
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .finished = true;
                    return Err(error);
                }
                slots[slot_index] = Some(result);
                received += 1;
            }
            Ok(SearchPhaseMessage::Skipped) => {
                outstanding = outstanding.saturating_sub(1);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(CoreError::new(
                    "internal_error",
                    "软件源搜索结果通道异常关闭",
                    false,
                ));
            }
        }
        {
            let mut schedule = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            schedule.rotate_due(rotation_delay, Instant::now());
            schedule.refill_active();
        }
        outstanding += submit_ready_phases(
            &shared,
            &sources,
            &sender,
            &runner,
            operation,
            GLOBAL_SEARCH_EXECUTOR
                .worker_count()
                .saturating_sub(outstanding),
        )?;
    }
    shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .finished = true;
    check_cancelled(operation)?;
    slots
        .into_iter()
        .map(|result| {
            result.ok_or_else(|| CoreError::new("internal_error", "软件源搜索阶段结果缺失", false))
        })
        .collect()
}

use crate::error::{CoreError, CoreResult};
use crate::operation::{self, OperationHandle, OperationKind, OperationState, OperationStatus};

use super::{
    browse::{validate_source, Browser},
    matching::{self, SearchQuery},
    model::{
        LibraryItem, LibrarySearchOptions, LibrarySearchResult, LibrarySource, LibrarySourceStatus,
    },
    rate_limit::RateLimiter,
    search_index,
    security::sanitize_access_code_error,
    session::LibraryTransport,
    static_index,
    url::{parse_folder_target, validate_page_url, SecurityPolicy},
};
use search_journal::{
    SearchJournal, SearchJournalAck, SearchJournalRead, SearchJournalState, SearchSourceUpdate,
    SearchStateUpdate,
};

#[derive(Clone)]
struct IncrementalSearchSession {
    operation: OperationHandle,
    publisher: Arc<IncrementalPublisher>,
    sequence: u64,
}

struct IncrementalSearchRegistry {
    sessions: Mutex<HashMap<String, Arc<IncrementalSearchSession>>>,
    next_sequence: AtomicU64,
}

impl IncrementalSearchRegistry {
    fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            next_sequence: AtomicU64::new(0),
        }
    }

    fn register(
        &self,
        operation: OperationHandle,
        publisher: Arc<IncrementalPublisher>,
    ) -> CoreResult<Arc<IncrementalSearchSession>> {
        let operation_id = operation.operation_id().to_owned();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = sessions.get(&operation_id) {
            if !existing.operation.status().state.is_terminal() {
                return Err(CoreError::new(
                    "operation_active",
                    "同名增量搜索仍在执行",
                    false,
                ));
            }
            sessions.remove(&operation_id);
        }
        while sessions.len() >= MAX_INCREMENTAL_SEARCHES {
            let evicted = sessions
                .iter()
                .filter(|(_, session)| session.operation.status().state.is_terminal())
                .min_by_key(|(_, session)| session.sequence)
                .map(|(operation_id, _)| operation_id.clone());
            if let Some(operation_id) = evicted {
                sessions.remove(&operation_id);
            } else {
                return Err(CoreError::new(
                    "operation_capacity",
                    "同时运行的增量搜索过多，请等待现有搜索结束",
                    true,
                ));
            }
        }
        let session = Arc::new(IncrementalSearchSession {
            operation,
            publisher,
            sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
        });
        sessions.insert(operation_id, session.clone());
        Ok(session)
    }

    fn session(&self, operation_id: &str) -> CoreResult<Arc<IncrementalSearchSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(operation_id)
            .cloned()
            .ok_or_else(|| CoreError::new("operation_not_found", "未找到指定增量搜索", false))
    }

    fn remove(&self, operation_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(operation_id);
    }
}

static INCREMENTAL_SEARCHES: Lazy<IncrementalSearchRegistry> =
    Lazy::new(IncrementalSearchRegistry::new);
static NEXT_SEARCH_JOURNAL_GENERATION: AtomicU64 = AtomicU64::new(1);

struct IncrementalPublisher {
    policy: SecurityPolicy,
    journal: Arc<Mutex<SearchJournal>>,
    published_keys: Mutex<HashSet<String>>,
    last_state_revision: Mutex<u64>,
    item_mapper: Option<IncrementalItemMapper>,
}

pub(crate) type IncrementalItemMapper =
    Arc<dyn Fn(LibraryItem) -> CoreResult<LibraryItem> + Send + Sync + 'static>;

impl IncrementalPublisher {
    fn new(policy: SecurityPolicy, item_mapper: Option<IncrementalItemMapper>) -> CoreResult<Self> {
        let generation = NEXT_SEARCH_JOURNAL_GENERATION.fetch_add(1, Ordering::Relaxed);
        let journal_id = format!("g{generation:016x}");
        Ok(Self {
            policy,
            journal: Arc::new(Mutex::new(SearchJournal::new(&journal_id)?)),
            published_keys: Mutex::new(HashSet::new()),
            last_state_revision: Mutex::new(0),
            item_mapper,
        })
    }

    fn publish_items(&self, items: &[LibraryItem]) -> CoreResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        // Keep journal and key updates in one lock order. A failed bounded
        // append therefore never marks an item as published or creates gaps.
        let mut journal = self
            .journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut published = self
            .published_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fresh = Vec::new();
        let mut keys = HashSet::new();
        for item in items {
            let key = search_item_key(item, &self.policy);
            if !published.contains(&key) && keys.insert(key) {
                fresh.push(match &self.item_mapper {
                    Some(mapper) => mapper(item.clone())?,
                    None => item.clone(),
                });
            }
        }
        journal.publish_items(fresh)?;
        published.extend(keys);
        Ok(())
    }

    fn publish_source(&self, source: SearchSourceUpdate) -> CoreResult<()> {
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .publish_source(source)
    }

    fn publish_operation(
        &self,
        status: &OperationStatus,
        error: Option<&CoreError>,
    ) -> CoreResult<()> {
        let mut last_revision = self
            .last_state_revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if status.revision <= *last_revision {
            return Ok(());
        }
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .publish_state(SearchStateUpdate {
                state: status.state.into(),
                operation_revision: status.revision,
                error_code: error.map(|error| error.code.to_owned()),
                error: error.map(|error| error.message.clone()),
            })?;
        *last_revision = status.revision;
        Ok(())
    }

    fn read(&self, cursor: Option<&str>, max_batches: usize) -> CoreResult<SearchJournalRead> {
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read(cursor, max_batches)
    }

    fn acknowledge(&self, cursor: &str) -> CoreResult<SearchJournalAck> {
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .acknowledge(cursor)
    }

    fn latest_cursor(&self) -> String {
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest_cursor()
    }

    fn acknowledged_cursor(&self) -> String {
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .acknowledged_cursor()
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncrementalSearchStart {
    pub(crate) operation_id: String,
    pub(crate) cursor: String,
    pub(crate) state: SearchJournalState,
    pub(crate) revision: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncrementalSearchControl {
    pub(crate) operation: OperationStatus,
    pub(crate) cursor: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncrementalSearchForget {
    pub(crate) operation_id: String,
    pub(crate) forgotten: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_incremental_search(
    operation_id: &str,
    query: String,
    sources: Vec<LibrarySource>,
    options: LibrarySearchOptions,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    initial_items: Vec<LibraryItem>,
    item_mapper: Option<IncrementalItemMapper>,
) -> CoreResult<IncrementalSearchStart> {
    let operation = operation::begin(Some(operation_id), OperationKind::LibrarySearch)?
        .ok_or_else(|| CoreError::new("internal_error", "增量搜索操作未注册", false))?;
    let publisher = match IncrementalPublisher::new(policy.clone(), item_mapper) {
        Ok(publisher) => Arc::new(publisher),
        Err(error) => {
            operation.finish_failed();
            let _ = operation::forget(operation_id);
            return Err(error);
        }
    };
    let initial = operation.status();
    if let Err(error) = publisher.publish_operation(&initial, None) {
        operation.finish_failed();
        let _ = operation::forget(operation_id);
        return Err(error);
    }
    if let Err(error) = publisher.publish_items(&initial_items) {
        operation.finish_failed();
        let _ = publisher.publish_operation(&operation.status(), Some(&error));
        let _ = operation::forget(operation_id);
        return Err(error);
    }
    let session = match INCREMENTAL_SEARCHES.register(operation.clone(), publisher.clone()) {
        Ok(session) => session,
        Err(error) => {
            operation.finish_failed();
            let _ = operation::forget(operation_id);
            return Err(error);
        }
    };
    let worker_operation = operation.clone();
    let worker_publisher = publisher.clone();
    let spawn = thread::Builder::new()
        .name(format!("lanzou-search-coordinator-{operation_id}"))
        .spawn(move || {
            let result = search_inner(
                query,
                sources,
                options,
                policy,
                limiter,
                Some(worker_operation.clone()),
                Some(worker_publisher.clone()),
            );
            worker_operation.finish_result(&result);
            let status = worker_operation.status();
            let _ = worker_publisher.publish_operation(&status, result.as_ref().err());
        });
    if spawn.is_err() {
        INCREMENTAL_SEARCHES.remove(operation_id);
        operation.finish_failed();
        let _ = publisher.publish_operation(&operation.status(), None);
        let _ = operation::forget(operation_id);
        return Err(CoreError::new(
            "internal_error",
            "无法启动增量搜索协调线程",
            true,
        ));
    }
    Ok(IncrementalSearchStart {
        operation_id: session.operation.operation_id().to_owned(),
        cursor: publisher.acknowledged_cursor(),
        state: initial.state.into(),
        revision: initial.revision,
    })
}

pub(crate) fn read_incremental_search(
    operation_id: &str,
    after_cursor: Option<&str>,
    acknowledge_cursor: Option<&str>,
    limit: usize,
) -> CoreResult<SearchJournalRead> {
    if !(1..=8).contains(&limit) {
        return Err(CoreError::invalid("增量搜索公开读取 limit 必须为 1-8"));
    }
    let session = INCREMENTAL_SEARCHES.session(operation_id)?;
    if let Some(cursor) = acknowledge_cursor.filter(|cursor| !cursor.is_empty()) {
        session.publisher.acknowledge(cursor)?;
    }
    session.publisher.read(after_cursor, limit)
}

pub(crate) fn pause_incremental_search(operation_id: &str) -> CoreResult<IncrementalSearchControl> {
    control_incremental_search(operation_id, OperationState::Paused)
}

pub(crate) fn resume_incremental_search(
    operation_id: &str,
) -> CoreResult<IncrementalSearchControl> {
    control_incremental_search(operation_id, OperationState::Running)
}

pub(crate) fn cancel_incremental_search(
    operation_id: &str,
) -> CoreResult<IncrementalSearchControl> {
    control_incremental_search(operation_id, OperationState::Cancelling)
}

pub(crate) fn forget_incremental_search(operation_id: &str) -> CoreResult<IncrementalSearchForget> {
    let session = INCREMENTAL_SEARCHES.session(operation_id)?;
    if !session.operation.status().state.is_terminal() {
        return Err(CoreError::new(
            "operation_active",
            "运行中的增量搜索不能清理",
            false,
        ));
    }
    operation::forget(operation_id)?;
    INCREMENTAL_SEARCHES.remove(operation_id);
    Ok(IncrementalSearchForget {
        operation_id: operation_id.to_owned(),
        forgotten: true,
    })
}

fn control_incremental_search(
    operation_id: &str,
    requested: OperationState,
) -> CoreResult<IncrementalSearchControl> {
    let session = INCREMENTAL_SEARCHES.session(operation_id)?;
    let status = match requested {
        OperationState::Paused => session.operation.pause(),
        OperationState::Running => session.operation.resume(),
        OperationState::Cancelling => session.operation.request_cancel(),
        _ => {
            return Err(CoreError::new(
                "internal_error",
                "增量搜索控制状态无效",
                false,
            ))
        }
    };
    session.publisher.publish_operation(&status, None)?;
    Ok(IncrementalSearchControl {
        operation: status,
        cursor: session.publisher.latest_cursor(),
    })
}

pub(crate) fn search(
    query: String,
    sources: Vec<LibrarySource>,
    options: LibrarySearchOptions,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    operation: Option<OperationHandle>,
) -> CoreResult<LibrarySearchResult> {
    let has_access_code = sources.iter().any(|source| !source.password.is_empty());
    search_inner(query, sources, options, policy, limiter, operation, None)
        .map_err(|error| sanitize_search_source_error(error, has_access_code))
}

fn search_inner(
    query: String,
    sources: Vec<LibrarySource>,
    options: LibrarySearchOptions,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    operation: Option<OperationHandle>,
    publisher: Option<Arc<IncrementalPublisher>>,
) -> CoreResult<LibrarySearchResult> {
    if let Some(operation) = &operation {
        operation.check_cancelled()?;
    }
    let trimmed_query = matching::java_trim(&query);
    if trimmed_query.is_empty()
        || trimmed_query.chars().count() > 100
        || trimmed_query.chars().any(matching::invalid_query_control)
    {
        return Err(CoreError::invalid("搜索关键词必须为 1-100 个有效字符"));
    }
    if sources.is_empty() || sources.len() > MAX_LIBRARY_SOURCES {
        return Err(CoreError::invalid("软件源数量必须为 1-4096 个"));
    }
    let options = options.normalized();
    let mut unique_sources = Vec::new();
    let mut source_ids = HashSet::new();
    for source in sources {
        validate_source(&source)?;
        let scope = search_folder_key(&source.share_url, &policy);
        if source_ids.insert((source.source_id.clone(), scope)) {
            unique_sources.push(source);
        }
    }
    if let Some(operation) = &operation {
        operation.set_total_units(unique_sources.len());
        operation.check_cancelled()?;
    }
    if trimmed_query.chars().count() == 1 {
        let folded_query = trimmed_query.to_lowercase();
        let mut seen_source_ids = HashSet::new();
        let sources = unique_sources
            .iter()
            .filter_map(|source| {
                let title = source_fallback_title(source);
                (title.to_lowercase().contains(&folded_query)
                    && seen_source_ids.insert(source.source_id.clone()))
                .then_some(LibrarySourceStatus {
                    source_id: source.source_id.clone(),
                    title,
                    found: 0,
                    error_code: None,
                    error: None,
                })
            })
            .collect::<Vec<_>>();
        if let Some(publisher) = &publisher {
            for source in &sources {
                publisher.publish_source(SearchSourceUpdate {
                    source_id: source.source_id.clone(),
                    title: source.title.clone(),
                    found: source.found,
                    completed: true,
                    error_code: None,
                    error: None,
                })?;
            }
        }
        if let Some(operation) = &operation {
            for _ in &unique_sources {
                operation.check_cancelled()?;
                operation.complete_unit(sources.len());
            }
        }
        return Ok(LibrarySearchResult {
            items: Vec::new(),
            sources,
        });
    }
    let mut progress_urls = HashSet::new();
    // Preload every warm index slot once, before any phase job runs. The whole
    // batch is published in global rank order so the incremental consumer and
    // the final merge see the same cache-first ordering.
    let warm_batch = Arc::new(preload_warm_index(
        &unique_sources,
        &query,
        &options,
        &policy,
        operation.as_ref(),
        publisher.as_deref(),
    )?);
    // Static index rows never touch the network. They are published once in
    // rank order after the warm cache batch, so the incremental consumer sees
    // the same priority (cache, then static, then fresh) as the final merge.
    let static_items = if options.index_enabled() {
        static_index::search_selected(
            &options.index_storage_root,
            &query,
            options.fuzzy_level,
            &unique_sources,
            &policy,
        )
    } else {
        Vec::new()
    };
    if let Some(publisher) = &publisher {
        if !static_items.is_empty() {
            publisher.publish_items(&static_items)?;
        }
    }
    let runner_query = query.clone();
    let runner_options = options.clone();
    let runner_policy = policy.clone();
    let runner_limiter = limiter.clone();
    let runner_operation = operation.clone();
    let runner_publisher = publisher.clone();
    let runner_warm = warm_batch.clone();
    let runner: SearchPhaseRunner = Arc::new(move |job| {
        search_phase(
            job,
            (&runner_query, &runner_options),
            runner_policy.clone(),
            runner_limiter.clone(),
            runner_operation.clone(),
            runner_publisher.clone(),
            &runner_warm,
        )
    });
    let mut source_progress = HashMap::<String, SourcePublicationProgress>::new();
    let mut remaining_scopes = HashMap::<String, usize>::new();
    for source in &unique_sources {
        *remaining_scopes
            .entry(source.source_id.clone())
            .or_default() += 1;
    }
    let phase_results = run_search_phase_jobs(
        &unique_sources,
        crate::parallelism::search_workers(unique_sources.len()),
        Duration::ZERO,
        operation.as_ref(),
        runner,
        |result, source_complete| {
            if let Some(error) = result
                .error
                .as_ref()
                .filter(|error| error.code == "search_backpressure")
            {
                return Err(error.clone());
            }
            if progress_urls.len() <= MAX_SEARCH_RESULTS {
                for item in &result.items {
                    progress_urls.insert(item.url.clone());
                    if progress_urls.len() > MAX_SEARCH_RESULTS {
                        break;
                    }
                }
            }
            if let Some(publisher) = &publisher {
                let progress = source_progress
                    .entry(result.source_id.clone())
                    .or_insert_with(|| SourcePublicationProgress {
                        title: result.fallback_title.clone(),
                        item_keys: HashSet::new(),
                        api_error: None,
                        directory_error: None,
                    });
                if let Some(title) = result
                    .title
                    .as_ref()
                    .filter(|title| !title.trim().is_empty())
                {
                    progress.title = title.clone();
                }
                progress.item_keys.extend(
                    result
                        .items
                        .iter()
                        .map(|item| search_item_key(item, &policy)),
                );
                match result.phase {
                    SearchPhase::Api => {
                        if result.error.is_some() {
                            progress.api_error = result.error.clone();
                        }
                    }
                    SearchPhase::Directory => {
                        if result.error.is_some() {
                            progress.directory_error = result.error.clone();
                        }
                    }
                }
                if source_complete {
                    let remaining = remaining_scopes
                        .get_mut(&result.source_id)
                        .expect("known source");
                    *remaining -= 1;
                }
                if source_complete && remaining_scopes[&result.source_id] == 0 {
                    let error = select_source_error(
                        progress.api_error.as_ref(),
                        progress.directory_error.as_ref(),
                        options.directory_enabled(),
                    );
                    publisher.publish_source(SearchSourceUpdate {
                        source_id: result.source_id.clone(),
                        title: progress.title.clone(),
                        found: progress.item_keys.len(),
                        completed: true,
                        error_code: error.map(|error| error.code.to_owned()),
                        error: error.map(|error| error.message.clone()),
                    })?;
                }
            }
            if source_complete {
                if let Some(operation) = &operation {
                    operation.complete_unit(progress_urls.len());
                }
            }
            Ok(())
        },
    )?;
    check_cancelled(operation.as_ref())?;
    merge_phase_results(
        unique_sources,
        phase_results,
        static_items,
        &policy,
        options.directory_enabled(),
    )
}

/// Read every source's warm slot in one pass and publish the merged batch in
/// global rank order. Returns the per-source slices the phase jobs reuse so a
/// warm source never opens a Browser or re-publishes duplicates.
fn preload_warm_index(
    sources: &[LibrarySource],
    query: &str,
    options: &LibrarySearchOptions,
    policy: &SecurityPolicy,
    operation: Option<&OperationHandle>,
    publisher: Option<&IncrementalPublisher>,
) -> CoreResult<WarmIndexBatch> {
    let mut batch = WarmIndexBatch {
        by_source: vec![None; sources.len()],
    };
    if !options.index_enabled() {
        return Ok(batch);
    }
    let Some(store) = open_index_store(options) else {
        return Ok(batch);
    };
    let prepared = search_index::index_query(query);
    let snapshots = match store.lookup(
        &prepared,
        sources,
        options.recursive_folders,
        options.fuzzy_level,
        policy,
        operation,
        search_index::now_ms(),
    ) {
        Ok(snapshots) => snapshots,
        Err(_) => {
            check_cancelled(operation)?;
            return Ok(batch);
        }
    };
    let mut ranked = RankedSearchItems::default();
    for (index, snapshot) in snapshots.into_iter().enumerate() {
        check_cancelled(operation)?;
        if let Some(snapshot) = snapshot {
            for item in &snapshot.items {
                ranked.insert(item.clone(), policy)?;
            }
            batch.by_source[index] = Some(snapshot);
        }
    }
    let all = ranked.finish();
    if let Some(publisher) = publisher {
        publisher.publish_items(&all)?;
    }
    Ok(batch)
}

#[cfg(test)]
fn collect_search_results(
    receiver: std::sync::mpsc::Receiver<(usize, SearchOneResult)>,
    result_count: usize,
    operation: Option<&OperationHandle>,
    progress_urls: &mut HashSet<String>,
) -> CoreResult<Vec<SearchOneResult>> {
    let mut slots = std::iter::repeat_with(|| None)
        .take(result_count)
        .collect::<Vec<Option<SearchOneResult>>>();
    for _ in 0..result_count {
        let (index, result) = receiver
            .recv()
            .map_err(|_| CoreError::new("internal_error", "软件源搜索结果通道异常关闭", false))?;
        if index >= result_count || slots[index].is_some() {
            return Err(CoreError::new(
                "internal_error",
                "软件源搜索结果顺序无效",
                false,
            ));
        }
        let items = match &result {
            Ok((_, _, items)) => items,
            Err((_, _, items, _)) => items,
        };
        if progress_urls.len() <= MAX_SEARCH_RESULTS {
            for item in items {
                progress_urls.insert(item.url.clone());
                if progress_urls.len() > MAX_SEARCH_RESULTS {
                    break;
                }
            }
        }
        slots[index] = Some(result);
        if let Some(operation) = operation {
            operation.complete_unit(progress_urls.len());
        }
    }
    slots
        .into_iter()
        .map(|result| {
            result.ok_or_else(|| CoreError::new("internal_error", "软件源搜索结果缺失", false))
        })
        .collect()
}

fn source_fallback_title(source: &LibrarySource) -> String {
    if source.title.is_empty() {
        "软件库".to_owned()
    } else {
        source.title.clone()
    }
}

fn search_phase(
    job: SearchPhaseJob,
    request: (&str, &LibrarySearchOptions),
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    operation: Option<OperationHandle>,
    publisher: Option<Arc<IncrementalPublisher>>,
    warm: &WarmIndexBatch,
) -> SearchPhaseResult {
    let (query, options) = request;
    let source = job.source;
    let source_id = source.source_id.clone();
    let fallback_title = source_fallback_title(&source);
    let prepared = matching::SearchQuery::new(query);
    let empty_phase =
        |source_index: usize, phase: SearchPhase, source_id: String| SearchPhaseResult {
            source_index,
            phase,
            source_id,
            fallback_title: fallback_title.clone(),
            title: None,
            items: Vec::new(),
            error: None,
        };
    // modeMask drives real scheduling. Directory and index are independent
    // bits: mask 5 (API + index) still reads the cache but never opens a
    // Browser. The directory phase is empty only when both bits are unset.
    if job.phase == SearchPhase::Directory
        && !options.directory_enabled()
        && !options.index_enabled()
    {
        return empty_phase(job.source_index, job.phase, source_id);
    }
    if job.phase == SearchPhase::Api && !options.api_enabled() {
        return empty_phase(job.source_index, job.phase, source_id);
    }
    // The source search API has no folderId parameter and always searches the
    // whole source. A virtual child can only use its own directory or index.
    if job.phase == SearchPhase::Api && !parse_folder_target(&source.share_url).folder_id.is_empty()
    {
        let has_warm_scope = warm
            .by_source
            .get(job.source_index)
            .and_then(Option::as_ref)
            .is_some_and(|snapshot| snapshot.complete);
        let mut result = empty_phase(job.source_index, job.phase, source_id);
        if !options.directory_enabled() && !has_warm_scope {
            result.error = Some(CoreError::new(
                "search_scope_unsupported",
                "源内搜索 API 不支持限定子目录，请启用目录搜索或使用已有索引",
                false,
            ));
        }
        return result;
    }
    if job.phase == SearchPhase::Directory {
        // Warm hits were already read and published in one global batch; reuse
        // the slice instead of touching the store or the network again.
        if let Some(Some(snapshot)) = warm.by_source.get(job.source_index) {
            if snapshot.complete || !options.directory_enabled() {
                return SearchPhaseResult {
                    source_index: job.source_index,
                    phase: job.phase,
                    source_id,
                    fallback_title,
                    title: Some(snapshot.title.clone()),
                    items: snapshot.items.clone(),
                    error: None,
                };
            }
        }
        // Index miss with the directory bit unset: answer "no persisted hit"
        // and stop. Never fall through to a network walk here.
        if !options.directory_enabled() {
            return empty_phase(job.source_index, job.phase, source_id);
        }
    }
    let has_access_code = !source.password.is_empty();
    let source_template = source.clone();
    let mut items = if job.phase == SearchPhase::Directory {
        warm.by_source
            .get(job.source_index)
            .and_then(Option::as_ref)
            .map(|snapshot| snapshot.items.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // Raw listing of the directory walk, kept separately from the query hit
    // set so a complete walk can publish a full index instead of a subset.
    let mut raw_entries: Vec<search_index::IndexEntry> = Vec::new();
    // Whether the directory walk reached its natural end. Only `Some(true)`
    // may publish a full index; a stalled loop that aborted, a failed child
    // folder and a bounded scan all report something else.
    let mut directory_complete = None;
    let result = (|| -> CoreResult<String> {
        check_cancelled(operation.as_ref())?;
        let mut browser = Browser::open_with_constraints(
            source,
            LibraryTransport::build(policy.clone())?,
            limiter.clone(),
            operation.as_ref(),
            Some(search_step_deadline()),
        )?;
        check_cancelled(operation.as_ref())?;
        let title = browser.source_title().to_owned();
        let mut seen = items
            .iter()
            .map(|item| search_item_key(item, &policy))
            .collect();
        match job.phase {
            SearchPhase::Api => search_remote_fast_path(
                &mut browser,
                &prepared,
                options,
                &policy,
                operation.as_ref(),
                &mut items,
                &mut seen,
                publisher.as_deref(),
            )?,
            SearchPhase::Directory => {
                let complete = search_directory_tree(
                    &source_template,
                    &mut browser,
                    &prepared,
                    options,
                    &policy,
                    limiter,
                    operation.as_ref(),
                    &mut items,
                    &mut seen,
                    &mut raw_entries,
                    publisher.as_deref(),
                    None,
                )?;
                directory_complete = Some(complete);
            }
        }
        check_cancelled(operation.as_ref())?;
        Ok(title)
    })();
    match result {
        Ok(title) => {
            // Only an unbounded walk that ended on `hasMore == false` for
            // every folder is a complete index. A stalled paging loop aborts
            // the phase instead of reaching here, a failed child folder reports
            // `false`, and a caller page bound (`maxPages`, single-page) keeps
            // the scan query-only even when it happens to end early.
            if directory_complete == Some(true) && options.bounded_page_limit().is_none() {
                if let Some(store) = open_index_store(options) {
                    let raw = search_index::dedupe_raw_entries(raw_entries, &policy);
                    let _ = store.store(
                        &source_template,
                        options.recursive_folders,
                        true,
                        &title,
                        &raw,
                        &policy,
                        search_index::now_ms(),
                    );
                }
            }
            SearchPhaseResult {
                source_index: job.source_index,
                phase: job.phase,
                source_id,
                fallback_title,
                title: Some(title),
                items,
                error: None,
            }
        }
        Err(error) => SearchPhaseResult {
            source_index: job.source_index,
            phase: job.phase,
            source_id,
            fallback_title,
            title: None,
            items,
            error: Some(sanitize_search_source_error(error, has_access_code)),
        },
    }
}

/// Open the persistent index for this request. Index reads/writes fail open:
/// an unusable root simply disables caching for the request.
fn open_index_store(options: &LibrarySearchOptions) -> Option<search_index::SearchIndexStore> {
    search_index::SearchIndexStore::open(&options.index_storage_root, options.index_retention_days)
        .ok()
        .flatten()
}

fn merge_phase_results(
    sources: Vec<LibrarySource>,
    phase_results: Vec<SearchPhaseResult>,
    static_items: Vec<LibraryItem>,
    policy: &SecurityPolicy,
    directory_enabled: bool,
) -> CoreResult<LibrarySearchResult> {
    let mut phases = std::iter::repeat_with(Vec::new)
        .take(sources.len())
        .collect::<Vec<Vec<SearchPhaseResult>>>();
    for result in phase_results {
        let Some(source_phases) = phases.get_mut(result.source_index) else {
            return Err(CoreError::new(
                "internal_error",
                "软件源搜索阶段索引无效",
                false,
            ));
        };
        source_phases.push(result);
    }

    let mut output = LibrarySearchResult::default();
    let mut ranked = RankedSearchItems::default();
    let mut status_positions = HashMap::<String, usize>::new();
    for (source_index, source) in sources.into_iter().enumerate() {
        let source_phases = &mut phases[source_index];
        if source_phases.len() != 2 {
            return Err(CoreError::new(
                "internal_error",
                "软件源搜索阶段结果缺失",
                false,
            ));
        }
        // Directory (which carries the warm index snapshot) wins a duplicate
        // URL over the network API, so the incremental path that publishes the
        // cache first reaches the same owner and `indexed` flag as this merge.
        source_phases.sort_by_key(|result| match result.phase {
            SearchPhase::Directory => 0_u8,
            SearchPhase::Api => 1_u8,
        });
        let mut title = source_fallback_title(&source);
        let mut api_error = None;
        let mut directory_error = None;
        for result in source_phases.drain(..) {
            if result.source_id != source.source_id || result.fallback_title.is_empty() {
                return Err(CoreError::new(
                    "internal_error",
                    "软件源搜索阶段身份无效",
                    false,
                ));
            }
            if let Some(value) = result.title.filter(|value| !value.trim().is_empty()) {
                title = value;
            }
            for item in result.items {
                ranked.insert(item, policy)?;
            }
            match result.phase {
                SearchPhase::Api => api_error = result.error,
                SearchPhase::Directory => directory_error = result.error,
            }
        }
        let error = select_source_error(
            api_error.as_ref(),
            directory_error.as_ref(),
            directory_enabled,
        )
        .cloned();
        if let Some(&position) = status_positions.get(&source.source_id) {
            let status = &mut output.sources[position];
            if status.error.is_none() {
                status.error_code = error.as_ref().map(|error| error.code.to_owned());
                status.error = error.map(|error| error.message);
            }
        } else {
            status_positions.insert(source.source_id.clone(), output.sources.len());
            output.sources.push(LibrarySourceStatus {
                source_id: source.source_id,
                title,
                found: 0,
                error_code: error.as_ref().map(|error| error.code.to_owned()),
                error: error.map(|error| error.message),
            });
        }
    }
    // Static rows fill only URLs that neither the cache nor the live phases
    // produced, so a fresh network result is never replaced by stale index
    // metadata.
    for item in static_items {
        ranked.insert_if_absent(item, policy)?;
    }
    output.items = ranked.finish();
    let mut found = HashMap::<&str, usize>::new();
    for item in &output.items {
        *found.entry(&item.source_id).or_default() += 1;
    }
    for source in &mut output.sources {
        source.found = found.get(source.source_id.as_str()).copied().unwrap_or(0);
    }
    Ok(output)
}

fn select_source_error<'a>(
    api_error: Option<&'a CoreError>,
    directory_error: Option<&'a CoreError>,
    directory_enabled: bool,
) -> Option<&'a CoreError> {
    ["share_cancelled", "password_required"]
        .into_iter()
        .find_map(|code| {
            api_error
                .filter(|error| error.code == code)
                .or_else(|| directory_error.filter(|error| error.code == code))
        })
        // When no directory backend ran, an API failure is the only signal the
        // caller has; it must stay visible instead of reading as success.
        .or(if directory_enabled { None } else { api_error })
        .or(directory_error)
}

pub(super) fn search_step_deadline() -> Instant {
    Instant::now() + SEARCH_NETWORK_BUDGET
}

fn sanitize_search_source_error(error: CoreError, has_access_code: bool) -> CoreError {
    if error.code == "share_cancelled" {
        error
    } else {
        sanitize_access_code_error(error, has_access_code)
    }
}

#[path = "search_api.rs"]
mod search_api;

use search_api::search_remote_fast_path;

#[path = "search_directory.rs"]
mod search_directory;

use search_directory::search_directory_tree;

pub(crate) fn index_scope(
    source: &LibrarySource,
    recursive: bool,
    policy: &SecurityPolicy,
    limiter: Arc<RateLimiter>,
    operation: &OperationHandle,
    on_page: &dyn Fn(&[search_index::IndexEntry]) -> CoreResult<()>,
) -> CoreResult<(String, Vec<search_index::IndexEntry>)> {
    operation.wait_for_transfer()?;
    let mut browser = Browser::open_with_constraints(
        source.clone(),
        LibraryTransport::build(policy.clone())?,
        limiter.clone(),
        Some(operation),
        Some(search_step_deadline()),
    )?;
    let title = browser.source_title().to_owned();
    let mut raw = Vec::new();
    let complete = search_directory_tree(
        source,
        &mut browser,
        &SearchQuery::new(""),
        &LibrarySearchOptions {
            recursive_folders: recursive,
            ..Default::default()
        },
        policy,
        limiter,
        Some(operation),
        &mut Vec::new(),
        &mut HashSet::new(),
        &mut raw,
        None,
        Some(on_page),
    )?;
    if !complete {
        return Err(CoreError::remote("目录索引未完整", true));
    }
    Ok((title, search_index::dedupe_raw_entries(raw, policy)))
}

pub(super) fn search_folder_key(value: &str, policy: &SecurityPolicy) -> Option<String> {
    let target = parse_folder_target(value);
    let mut root = validate_page_url(&target.root_url, policy).ok()?;
    root.set_fragment(None);
    Some(format!("{}\n{}", root, target.folder_id))
}

pub(super) fn append_matching(
    items: &mut Vec<LibraryItem>,
    seen: &mut HashSet<String>,
    item: LibraryItem,
    query: &SearchQuery,
    filter_level: Option<u8>,
    policy: &SecurityPolicy,
) -> CoreResult<()> {
    let accepted = match filter_level {
        Some(level) => name_matches(&item.title, query, level),
        // The source-local search API already applied its own matching; its
        // rows are returned as-is instead of being re-filtered by directory
        // fuzzy rules.
        None => true,
    };
    if accepted && seen.insert(search_item_key(&item, policy)) {
        if items.len() >= MAX_SEARCH_RESULTS {
            return Err(CoreError::remote("搜索结果超过 50000 条，停止收集", false));
        }
        items.push(item);
    }
    Ok(())
}
pub(super) fn search_item_key(item: &LibraryItem, policy: &SecurityPolicy) -> String {
    if item.is_folder {
        if let Some(key) = search_folder_key(&item.url, policy) {
            return format!("folder\n{key}");
        }
    }
    let normalized = validate_page_url(&item.url, policy)
        .map(|mut url| {
            url.set_fragment(None);
            url.to_string()
        })
        .unwrap_or_else(|_| item.url.clone());
    format!("file\n{normalized}")
}

pub(super) fn check_cancelled(operation: Option<&OperationHandle>) -> CoreResult<()> {
    operation.map_or(Ok(()), OperationHandle::check_cancelled)
}

/// The folded match contract shared by directory, API and catalog local item
/// search: rank `>= 0` means the value matches at `level` (0..=3).
pub(super) fn name_matches(title: &str, query: &SearchQuery, level: u8) -> bool {
    matching::match_rank(title, query, level) >= 0
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
