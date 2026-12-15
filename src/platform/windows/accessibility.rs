//! Incremental Windows UI Automation scanning.
//!
//! A backend-owned worker keeps COM and UIA on one MTA thread. Traversal is
//! deliberately incremental: usable targets are published before the full tree
//! has been visited, while input and tray handling remain responsive.

use std::cell::RefCell;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use smallvec::SmallVec;
use windows::Win32::Foundation::{
    HWND, LPARAM, POINT, RECT, RPC_E_CALL_COMPLETE, RPC_E_NO_CONTEXT,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, HDC, HMONITOR, MONITOR_DEFAULTTONULL, MonitorFromRect,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCancelCall, CoCreateInstance, CoDisableCallCancellation,
    CoEnableCallCancellation,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    AutomationElementMode_None, CUIAutomation, IUIAutomation, IUIAutomation2,
    IUIAutomationCacheRequest, IUIAutomationCondition, IUIAutomationElement,
    IUIAutomationElementArray, TreeScope_Descendants, TreeScope_Subtree,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_IsEnabledPropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsKeyboardFocusablePropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
    UIA_NamePropertyId, UIA_PROPERTY_ID,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GWL_EXSTYLE, GWL_STYLE, GetWindowRect, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, Interface};

use super::ui_scan::ScanSource;
use crate::api::command::{UiScanRequest, UiScanStatus};
use crate::api::geometry::{Rect, SemanticRole, UiTarget};
use crate::platform::common::spatial_index::NativeTargetDeduper;
use crate::support::worker::WorkerJoin;

const MAX_SCAN_WINDOWS: usize = 16;
type InlineScanWindows = SmallVec<[ScanWindow; MAX_SCAN_WINDOWS]>;
type InlineOccluders = SmallVec<[Rect; MAX_SCAN_WINDOWS]>;
const MIN_SCAN_TIMEOUT_MS: u64 = 250;
const MAX_SCAN_TIMEOUT_MS: u64 = 30_000;
const UIA_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

fn request_call_cancellation(thread_id: u32) {
    if thread_id != 0 {
        // SAFETY: `thread_id` belongs to the live worker thread, which enabled
        // COM call cancellation before accepting jobs. A zero-second timeout
        // requests cancellation without blocking the engine thread.
        if let Err(error) = unsafe { CoCancelCall(thread_id, 0) }
            && !cancellation_context_is_gone(error.code())
        {
            crate::report_error!("windows-uia", "cannot cancel blocked UIA call: {error}");
        }
    }
}

fn cancellation_context_is_gone(code: windows::core::HRESULT) -> bool {
    // These are expected races when cancellation arrives just before a
    // provider call begins or just after it returns.
    code == RPC_E_NO_CONTEXT || code == RPC_E_CALL_COMPLETE
}

struct ScanJob {
    request: Arc<WindowsScanPlan>,
    generation: u64,
    work: ScanWork,
}

pub(super) enum ScanWork {
    Complete(ScanSource),
    Preview(crate::platform::common::scan_fusion::Sink),
}

impl ScanJob {
    fn complete_region(&self, bounds: Rect) {
        let sink = match &self.work {
            ScanWork::Complete(source) => source.sink(),
            ScanWork::Preview(sink) => sink.clone(),
        };
        sink.progress(
            crate::platform::common::spatial_index::TargetSource::Accessibility,
            crate::platform::common::scan_progress::Progress::Complete(bounds),
        );
    }
    fn publish(&self, targets: Vec<UiTarget>) {
        match &self.work {
            ScanWork::Complete(source) => {
                source.push(targets);
            }
            ScanWork::Preview(sink) => {
                sink.submit(
                    crate::platform::common::spatial_index::TargetSource::Accessibility,
                    targets,
                );
            }
        }
    }

    fn finish(self, status: UiScanStatus) {
        match self.work {
            ScanWork::Complete(source) => source.finish(status),
            ScanWork::Preview(_) => {
                if let UiScanStatus::Failed(error) = status {
                    crate::report_warning!("windows-uia", "optional UIA preview failed: {error}");
                }
            }
        }
    }
}

#[derive(Default)]
struct QueueState {
    pending: Option<ScanJob>,
    active: Option<(u64, u64)>,
    stopping: bool,
}

struct SharedQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
    latest_generation: AtomicU64,
    stopping: AtomicBool,
}

impl Default for SharedQueue {
    fn default() -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
            latest_generation: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
        }
    }
}

/// Backend-owned UIA worker. `stop` is idempotent and joins the COM thread.
pub struct UiAutomationWorker {
    shared: Arc<SharedQueue>,
    thread_id: Arc<AtomicU32>,
    worker: Option<WorkerJoin>,
}

impl UiAutomationWorker {
    pub fn start() -> Result<Self, String> {
        let shared = Arc::new(SharedQueue::default());
        let worker_shared = Arc::clone(&shared);
        let thread_id = Arc::new(AtomicU32::new(0));
        let worker_thread_id = Arc::clone(&thread_id);
        let worker = WorkerJoin::spawn(
            "Windows UI Automation",
            std::thread::Builder::new().name("keysteer-uia".into()),
            move || worker_main(worker_shared, worker_thread_id),
        )?;
        Ok(Self {
            shared,
            thread_id,
            worker: Some(worker),
        })
    }

    pub fn submit(
        &self,
        request: Arc<WindowsScanPlan>,
        generation: u64,
        work: ScanWork,
    ) -> Result<(), String> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.stopping {
            return Err("UI Automation worker is stopping".into());
        }
        self.shared
            .latest_generation
            .store(generation, Ordering::Release);
        let replaced = state.pending.replace(ScanJob {
            request,
            generation,
            work,
        });
        let cancel_active = state
            .active
            .is_some_and(|(_, active_generation)| active_generation != generation);
        if cancel_active {
            // Keep the queue lock until cancellation has been requested. The
            // worker cannot finish the old job and pick up this new one in the
            // small interval before CoCancelCall, so the new call can never be
            // cancelled by mistake.
            let thread_id = self.thread_id.load(Ordering::Acquire);
            request_call_cancellation(thread_id);
        }
        self.shared.ready.notify_one();
        drop(state);
        drop(replaced);
        Ok(())
    }

    pub fn cancel(&self, request_id: Option<u64>) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let pending = if state
            .pending
            .as_ref()
            .is_some_and(|job| request_id.is_none_or(|id| job.request.id == id))
        {
            state.pending.take()
        } else {
            None
        };
        let cancel_active = state
            .active
            .is_some_and(|(active_id, _)| request_id.is_none_or(|id| active_id == id));
        // A newer queued generation is already cancelling the old active job.
        // Cancelling that old id must not invalidate its queued replacement.
        if pending.is_some() || cancel_active && state.pending.is_none() {
            self.shared.latest_generation.store(0, Ordering::Release);
        }
        if cancel_active {
            // Keep the queue lock until the request is sent, so this worker
            // cannot finish the old job and begin a newer generation first.
            let thread_id = self.thread_id.load(Ordering::Acquire);
            request_call_cancellation(thread_id);
        }
        drop(state);
        if let Some(pending) = pending {
            pending.finish(UiScanStatus::ContextChanged);
        }
    }

    pub fn stop(&mut self) -> Result<(), String> {
        let now = Instant::now();
        let deadline = now.checked_add(UIA_SHUTDOWN_WAIT).unwrap_or(now);
        self.stop_until(deadline)
    }

    pub(super) fn request_stop(&self) {
        let pending = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.stopping = true;
            self.shared.stopping.store(true, Ordering::Release);
            let pending = state.pending.take();
            if state.active.is_some() {
                // Keep the active worker alive until cancellation is sent, as
                // cancel() does; finish_job must take this lock before exit.
                let thread_id = self.thread_id.load(Ordering::Acquire);
                request_call_cancellation(thread_id);
            }
            self.shared.ready.notify_all();
            pending
        };
        drop(pending);
    }

    pub fn stop_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.request_stop();
        let Some(worker) = self.worker.as_mut() else {
            return Ok(());
        };
        worker.join_until(deadline)?;
        self.worker.take();
        Ok(())
    }
}

impl Drop for UiAutomationWorker {
    fn drop(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(WorkerJoin::shutdown_failure_was_returned)
        {
            return;
        }
        if let Err(error) = self.stop() {
            crate::support::logging::report_error("windows-uia", &error);
        }
    }
}

struct ComApartment {
    _apartment: super::native::ComApartment,
}

impl ComApartment {
    fn initialise() -> Result<Self, String> {
        let apartment = super::native::ComApartment::initialise()?;
        // SAFETY: the thread-bound apartment is initialized on this UIA owner
        // thread. If enabling cancellation fails, the local guard releases it.
        unsafe { CoEnableCallCancellation(None) }
            .map_err(|error| format!("CoEnableCallCancellation failed: {error}"))?;
        Ok(Self {
            _apartment: apartment,
        })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: this guard is dropped on the same thread that successfully
        // enabled COM call cancellation.
        if let Err(error) = unsafe { CoDisableCallCancellation(None) } {
            crate::report_error!(
                "windows-uia",
                "cannot disable UIA call cancellation: {error}"
            );
        }
        // The apartment field is released after call cancellation is disabled.
    }
}

/// Immutable UIA query objects retained by the worker's MTA.
///
/// They describe which properties to cache and whether to filter for
/// interactive controls; no window or element from an earlier scan is kept.
struct UiaQueryPlan {
    cache: IUIAutomationCacheRequest,
    all: IUIAutomationCondition,
    subtree: Option<IUIAutomationCacheRequest>,
    interactive: Option<(
        IUIAutomationCondition,
        IUIAutomationCacheRequest,
        Option<IUIAutomationCacheRequest>,
    )>,
}

impl UiaQueryPlan {
    fn new(automation: &IUIAutomation) -> Result<Self, String> {
        let cache = create_cache_request(automation, false)?;
        // SAFETY: the live automation interface creates an owned immutable
        // condition on its owning MTA thread.
        let all = unsafe { automation.CreateTrueCondition() }
            .map_err(|error| format!("cannot create the UIA scan condition: {error}"))?;
        let subtree = subtree_cache(automation, &cache, &all);
        let interactive = match create_interactive_condition(automation).and_then(|condition| {
            create_cache_request(automation, true).map(|cache| {
                let subtree = subtree_cache(automation, &cache, &condition);
                (condition, cache, subtree)
            })
        }) {
            Ok(query) => Some(query),
            Err(error) => {
                crate::report_warning!(
                    "windows-uia",
                    "cannot prepare interactive UIA query; clickable scans will filter cached properties locally: {error}"
                );
                None
            }
        };
        Ok(Self {
            cache,
            all,
            subtree,
            interactive,
        })
    }

    fn condition(
        &self,
        clickable_only: bool,
    ) -> (
        &IUIAutomationCacheRequest,
        &IUIAutomationCondition,
        bool,
        Option<&IUIAutomationCacheRequest>,
    ) {
        if clickable_only && let Some((condition, cache, subtree)) = self.interactive.as_ref() {
            (cache, condition, true, subtree.as_ref())
        } else {
            (&self.cache, &self.all, false, self.subtree.as_ref())
        }
    }
}

fn subtree_cache(
    automation: &IUIAutomation,
    cache: &IUIAutomationCacheRequest,
    condition: &IUIAutomationCondition,
) -> Option<IUIAutomationCacheRequest> {
    // SAFETY: configure a fresh, worker-local clone using interfaces from the
    // same MTA. Retain the original cache's view as well as the search condition;
    // dropping the former would admit additional raw-view elements.
    let result = unsafe {
        (|| -> windows::core::Result<_> {
            let subtree = cache.Clone()?;
            let filter = automation.CreateAndCondition(condition, &cache.TreeFilter()?)?;
            subtree.SetTreeFilter(&filter)?;
            subtree.SetTreeScope(TreeScope_Subtree)?;
            subtree.SetAutomationElementMode(AutomationElementMode_None)?;
            Ok(subtree)
        })()
    };
    match result {
        Ok(cache) => Some(cache),
        Err(error) => {
            crate::report_warning!(
                "windows-uia",
                "cannot prepare a UIA subtree snapshot; using descendant queries: {error}"
            );
            None
        }
    }
}

enum CachedDescendants {
    Flat {
        elements: IUIAutomationElementArray,
        next: i32,
        count: i32,
    },
    Tree {
        pending: Option<IUIAutomationElement>,
        parents: SmallVec<[(IUIAutomationElementArray, i32, i32); 8]>,
    },
}

impl CachedDescendants {
    fn query(
        root: &IUIAutomationElement,
        condition: &IUIAutomationCondition,
        cache: &IUIAutomationCacheRequest,
        subtree: Option<&IUIAutomationCacheRequest>,
        can_retry: impl Fn() -> bool,
    ) -> windows::core::Result<Self> {
        // SAFETY: all interfaces belong to this worker's MTA. The snapshot
        // contains fresh values for this query only; no live element escapes.
        // A provider timeout must not trigger another full provider call.
        unsafe {
            if let Some(subtree) = subtree {
                match root.BuildUpdatedCache(subtree) {
                    Ok(snapshot) => {
                        return Ok(Self::Tree {
                            pending: Some(snapshot),
                            parents: SmallVec::new(),
                        });
                    }
                    Err(error) if subtree_is_unsupported(error.code()) && can_retry() => {}
                    Err(error) => return Err(error),
                }
            }
            let elements = root.FindAllBuildCache(TreeScope_Descendants, condition, cache)?;
            let count = elements.Length()?.max(0);
            Ok(Self::Flat {
                elements,
                next: 0,
                count,
            })
        }
    }

    fn next(&mut self) -> windows::core::Result<Option<IUIAutomationElement>> {
        // SAFETY: arrays own their cached COM references; all indices are
        // checked against Length. GetCachedChildren reads the existing snapshot
        // without a provider query. A successful null child collection is
        // projected by windows-rs as an error carrying S_OK and denotes a leaf;
        // actual failed HRESULTs must still be reported.
        unsafe {
            match self {
                Self::Flat {
                    elements,
                    next,
                    count,
                } => {
                    if *next >= *count {
                        return Ok(None);
                    }
                    let element = elements.GetElement(*next)?;
                    *next += 1;
                    Ok(Some(element))
                }
                Self::Tree { pending, parents } => {
                    if let Some(parent) = pending.take() {
                        match parent.GetCachedChildren() {
                            Ok(children) => {
                                let count = children.Length()?.max(0);
                                if count != 0 {
                                    parents.push((children, 0, count));
                                }
                            }
                            Err(error) if error.code().is_ok() => {}
                            Err(error) => return Err(error),
                        }
                    }
                    while let Some((children, next, count)) = parents.last_mut() {
                        if *next == *count {
                            parents.pop();
                            continue;
                        }
                        let element = children.GetElement(*next)?;
                        *next += 1;
                        *pending = Some(element.clone());
                        return Ok(Some(element));
                    }
                    Ok(None)
                }
            }
        }
    }
}

fn subtree_is_unsupported(code: windows::core::HRESULT) -> bool {
    use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
    use windows::Win32::UI::Accessibility::UIA_E_NOTSUPPORTED;

    code == E_NOINTERFACE || code == E_NOTIMPL || code.0 as u32 == UIA_E_NOTSUPPORTED
}

fn worker_main(shared: Arc<SharedQueue>, thread_id: Arc<AtomicU32>) {
    thread_id.store(super::native::current_thread_id(), Ordering::Release);
    let apartment = match ComApartment::initialise() {
        Ok(apartment) => apartment,
        Err(error) => {
            fail_jobs_until_stopped(&shared, error);
            thread_id.store(0, Ordering::Release);
            return;
        }
    };
    // SAFETY: the current worker owns an initialized MTA apartment and requests
    // the documented in-process UI Automation class/interface pair.
    let automation: IUIAutomation =
        match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
            Ok(automation) => automation,
            Err(error) => {
                fail_jobs_until_stopped(&shared, format!("cannot create UI Automation: {error}"));
                drop(apartment);
                thread_id.store(0, Ordering::Release);
                return;
            }
        };
    // IUIAutomation2 is optional. Keep its interface when available so every
    // request can install its own adaptive timeout before querying providers.
    let automation2 = match automation.cast::<IUIAutomation2>() {
        Ok(automation2) => Some(automation2),
        Err(error) => {
            crate::report_warning!(
                "windows-uia",
                "IUIAutomation2 is unavailable; continuing with base UI Automation: {error}"
            );
            None
        }
    };
    let query_plan = match UiaQueryPlan::new(&automation) {
        Ok(plan) => plan,
        Err(error) => {
            fail_jobs_until_stopped(&shared, error);
            drop(automation2);
            drop(automation);
            drop(apartment);
            thread_id.store(0, Ordering::Release);
            return;
        }
    };
    crate::support::perf_probe::mark("uia_prewarm_ready");
    crate::support::perf_probe::mark("uia_ready");

    let mut configured_timeout = None;
    while let Some(job) = next_job(&shared) {
        let id = job.request.id;
        let generation = job.generation;
        run_scan(
            job,
            &automation,
            automation2.as_ref(),
            &query_plan,
            &shared,
            &mut configured_timeout,
        );
        finish_job(&shared, id, generation);
    }
    // COM interfaces must be released before the apartment is uninitialised.
    drop(query_plan);
    drop(automation2);
    drop(automation);
    drop(apartment);
    thread_id.store(0, Ordering::Release);
}

fn next_job(shared: &SharedQueue) -> Option<ScanJob> {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    while state.pending.is_none() && !state.stopping {
        state = shared
            .ready
            .wait(state)
            .unwrap_or_else(|error| error.into_inner());
    }
    if state.stopping {
        None
    } else {
        let job = state.pending.take();
        state.active = job.as_ref().map(|job| (job.request.id, job.generation));
        job
    }
}

fn finish_job(shared: &SharedQueue, id: u64, generation: u64) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if state.active == Some((id, generation)) {
        state.active = None;
    }
}

fn fail_jobs_until_stopped(shared: &SharedQueue, error: String) {
    while let Some(job) = next_job(shared) {
        job.finish(UiScanStatus::Failed(error.clone()));
    }
}

fn is_current(shared: &SharedQueue, generation: u64) -> bool {
    !shared.stopping.load(Ordering::Acquire)
        && shared.latest_generation.load(Ordering::Acquire) == generation
}

#[inline]
fn context_is_current(shared: &SharedQueue, generation: u64, plan: &WindowsScanPlan) -> bool {
    is_current(shared, generation) && plan.target_is_current()
}

fn run_scan(
    job: ScanJob,
    automation: &IUIAutomation,
    automation2: Option<&IUIAutomation2>,
    query_plan: &UiaQueryPlan,
    shared: &SharedQueue,
    configured_timeout: &mut Option<u32>,
) {
    let timeout_ms = scan_timeout_ms(job.request.timeout_ms);
    if let Some(automation2) = automation2
        && timeout_needs_configuration(*configured_timeout, timeout_ms)
    {
        // SAFETY: `automation2` is a live interface on its owning MTA thread and
        // timeout_ms is clamped to the supported positive range.
        let connection_set = unsafe { automation2.SetConnectionTimeout(timeout_ms) };
        if let Err(error) = &connection_set {
            crate::report_warning!(
                "windows-uia",
                "cannot set UIA connection timeout; continuing with provider defaults: {error}"
            );
        }
        // SAFETY: `automation2` is a live interface on its owning MTA thread and
        // timeout_ms is clamped to the supported positive range.
        let transaction_set = unsafe { automation2.SetTransactionTimeout(timeout_ms) };
        if let Err(error) = &transaction_set {
            crate::report_warning!(
                "windows-uia",
                "cannot set UIA transaction timeout; continuing with provider defaults: {error}"
            );
        }
        if connection_set.is_ok() && transaction_set.is_ok() {
            *configured_timeout = Some(timeout_ms);
        }
    }

    let status = match stream_scan(automation, query_plan, &job, shared) {
        Ok(status) => status,
        Err(error) => UiScanStatus::Failed(format!("UI Automation scan failed: {error}")),
    };
    job.finish(status);
}

fn scan_timeout_ms(requested: u64) -> u32 {
    requested.clamp(MIN_SCAN_TIMEOUT_MS, MAX_SCAN_TIMEOUT_MS) as u32
}

#[inline]
fn timeout_needs_configuration(configured: Option<u32>, requested: u32) -> bool {
    configured != Some(requested)
}

fn is_timeout_hresult(code: i32) -> bool {
    matches!(code as u32, 0x8013_1505 | 0x8007_05B4 | 0x8001_011F)
}

fn is_timeout_error(error: &windows::core::Error) -> bool {
    is_timeout_hresult(error.code().0)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ScanWindow {
    hwnd: isize,
    pub(super) bounds: Rect,
    /// Prefix length in the plan's shared front-to-back occluder array.
    occluder_end: usize,
}

/// Immutable, generation-scoped Windows scan input shared by UIA and Vision.
///
/// The request, native target identity and visibility snapshot live in one
/// allocation. Provider jobs only clone the `Arc`, so Hybrid does not clone
/// role/config vectors or a per-window occluder list.
pub(super) struct WindowsScanPlan {
    request: UiScanRequest,
    pub(super) priority: crate::platform::common::scan_priority::ScanPriority,
    target_hwnd: isize,
    target_process_id: u32,
    target_bounds: Rect,
    activate: bool,
    scan_bounds: Rect,
    windows: InlineScanWindows,
    occluders: InlineOccluders,
}

impl Deref for WindowsScanPlan {
    type Target = UiScanRequest;

    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

impl WindowsScanPlan {
    pub(super) fn activation_process(&self) -> Option<u32> {
        self.activate.then_some(self.target_process_id)
    }

    pub(super) fn try_activate(&self) {
        if self.activate {
            super::native::try_activate_window(self.target_hwnd());
        }
    }
    pub(super) fn target_hwnd(&self) -> HWND {
        HWND(self.target_hwnd as *mut core::ffi::c_void)
    }

    pub(super) fn scan_bounds(&self) -> Rect {
        self.scan_bounds
    }

    pub(super) fn progress_regions(&self, preview: bool) -> Vec<Rect> {
        self.windows()
            .iter()
            .chain(
                self.windows()
                    .iter()
                    .skip(if preview { 1 } else { self.windows().len() }),
            )
            .map(|window| window.bounds)
            .collect()
    }

    fn windows(&self) -> &[ScanWindow] {
        &self.windows
    }

    pub(super) fn worker_count(&self) -> usize {
        if matches!(
            self.scope,
            crate::api::UiScanScope::Screen | crate::api::UiScanScope::All
        ) {
            self.windows.len().clamp(1, 2)
        } else {
            1
        }
    }

    fn window_occluders(&self, window: &ScanWindow) -> &[Rect] {
        &self.occluders[..window.occluder_end]
    }

    pub(super) fn target_is_current(&self) -> bool {
        if matches!(
            self.scope,
            crate::api::UiScanScope::Screen | crate::api::UiScanScope::All
        ) {
            return self.windows.iter().all(|window| {
                let Some((root, _, bounds)) = scannable_target(window.hwnd()) else {
                    return false;
                };
                let bounds = if root == window.hwnd() {
                    Some(bounds)
                } else {
                    window_bounds(window.hwnd())
                };
                bounds.and_then(|bounds| bounds.intersect(&self.scan_bounds)) == Some(window.bounds)
            });
        }
        let target_hwnd = self.target_hwnd();
        if target_hwnd.is_invalid() || !super::native::is_window(target_hwnd) {
            return false;
        }
        let mut process_id = 0;
        super::native::window_thread_process_id(target_hwnd, Some(&mut process_id));
        process_id == self.target_process_id
            && window_bounds(target_hwnd) == Some(self.target_bounds)
            && self.windows.iter().all(|window| {
                let hwnd = window.hwnd();
                !hwnd.is_invalid()
                    && super::native::is_window(hwnd)
                    && window_bounds(hwnd).and_then(|bounds| bounds.intersect(&self.scan_bounds))
                        == Some(window.bounds)
            })
    }

    pub(super) fn target_center_is_visible(&self, target: &UiTarget) -> bool {
        let center = target.rect.center();
        if !self.screen_bounds.is_empty()
            && !self
                .screen_bounds
                .iter()
                .any(|screen| screen.contains(&center))
        {
            return false;
        }
        if matches!(
            self.scope,
            crate::api::UiScanScope::Screen | crate::api::UiScanScope::All
        ) {
            return self.scan_bounds.contains(&center);
        }
        self.windows.iter().any(|window| {
            window.bounds.contains(&center)
                && !self
                    .window_occluders(window)
                    .iter()
                    .any(|rect| rect.contains(&center))
        })
    }
}

#[cfg(test)]
pub(super) fn test_scan_plan(request: UiScanRequest) -> Arc<WindowsScanPlan> {
    let bounds = request
        .bounds
        .unwrap_or_else(|| Rect::new(0.0, 0.0, 1_920.0, 1_080.0));
    Arc::new(WindowsScanPlan {
        request,
        priority: Default::default(),
        target_hwnd: 0,
        target_process_id: 0,
        target_bounds: bounds,
        activate: false,
        scan_bounds: bounds,
        windows: SmallVec::from_slice(&[ScanWindow {
            hwnd: 0,
            bounds,
            occluder_end: 0,
        }]),
        occluders: SmallVec::new(),
    })
}

impl ScanWindow {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut core::ffi::c_void)
    }
}

fn rect_from_native(rect: RECT) -> Option<Rect> {
    let width = i64::from(rect.right) - i64::from(rect.left);
    let height = i64::from(rect.bottom) - i64::from(rect.top);
    (width > 0 && height > 0).then(|| {
        Rect::new(
            rect.left as f64,
            rect.top as f64,
            width as f64,
            height as f64,
        )
    })
}

fn native_rect(rect: Rect) -> RECT {
    RECT {
        left: rect.left().floor() as i32,
        top: rect.top().floor() as i32,
        right: rect.right().ceil() as i32,
        bottom: rect.bottom().ceil() as i32,
    }
}

/// DWM's extended frame excludes the invisible resize border and drop shadow.
/// Fall back to GetWindowRect for classic controls and windows without DWM.
pub(super) fn window_bounds(hwnd: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a correctly sized writable out-buffer and `hwnd` is
    // borrowed only for this synchronous DWM query.
    let dwm_rect = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm_rect.is_err()
        // SAFETY: `rect` is a valid writable out-parameter and `hwnd` is only
        // borrowed for this synchronous fallback query.
        && unsafe { GetWindowRect(hwnd, &mut rect) }.is_err()
    {
        return None;
    }
    rect_from_native(rect)
}

pub(super) fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a correctly sized writable out-buffer and `hwnd` is
    // borrowed only for this synchronous DWM query.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok_and(|_| cloaked != 0)
}

fn class_name_is_shell_surface(hwnd: HWND) -> bool {
    fn ascii_lower(unit: u16) -> u16 {
        if unit >= u16::from(b'A') && unit <= u16::from(b'Z') {
            unit + u16::from(b'a' - b'A')
        } else {
            unit
        }
    }

    let mut class_name = [0u16; 64];
    let length = super::native::window_class_name(hwnd, &mut class_name);
    let class_name = &class_name[..length.min(class_name.len())];
    [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
    ]
    .iter()
    .any(|expected| {
        class_name
            .iter()
            .copied()
            .map(ascii_lower)
            .eq(expected.encode_utf16().map(ascii_lower))
    })
}

fn normalize_root_owner(hwnd: HWND) -> HWND {
    if hwnd.is_invalid() {
        return hwnd;
    }
    let root = super::native::root_owner(hwnd);
    if root.is_invalid() { hwnd } else { root }
}

pub(super) fn scannable_target(hwnd: HWND) -> Option<(HWND, u32, Rect)> {
    ordinary_window_target(hwnd, false)
}

fn visible_target_root(hwnd: HWND) -> Option<HWND> {
    visible_target_root_with(
        hwnd,
        normalize_root_owner,
        super::native::root_window,
        |window| super::native::is_window_visible(window) && !is_cloaked(window),
    )
}

fn visible_target_root_with(
    hwnd: HWND,
    owner: impl FnOnce(HWND) -> HWND,
    parent_root: impl FnOnce(HWND) -> HWND,
    mut visible: impl FnMut(HWND) -> bool,
) -> Option<HWND> {
    if hwnd.is_invalid() {
        return None;
    }
    let root = owner(hwnd);
    if !root.is_invalid() && visible(root) {
        return Some(root);
    }
    if root == hwnd {
        return None;
    }
    // A visible application may be owned by a hidden bookkeeping window.
    // WindowFromPoint can return a child control, so fall back through parents
    // (GA_ROOT), never to that child. Keep raw ownership queries unchanged.
    let top = parent_root(hwnd);
    (!top.is_invalid() && top != root && visible(top)).then_some(top)
}

pub(super) fn ordinary_window_target(
    hwnd: HWND,
    include_minimized: bool,
) -> Option<(HWND, u32, Rect)> {
    let hwnd = visible_target_root(hwnd)?;
    let desktop = super::native::desktop_window();
    let valid = super::native::is_window(hwnd);
    if hwnd.is_invalid()
        || hwnd == desktop
        || !valid
        || (!include_minimized && super::native::is_window_iconic(hwnd))
        || super::native::window_long(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0
        || class_name_is_shell_surface(hwnd)
    {
        return None;
    }
    let mut process_id = 0;
    super::native::window_thread_process_id(hwnd, Some(&mut process_id));
    if process_id == 0 || process_id == std::process::id() {
        return None;
    }
    window_bounds(hwnd).map(|bounds| (hwnd, process_id, bounds))
}

fn native_point_in_rect(point: POINT, rect: Rect) -> bool {
    let x = f64::from(point.x);
    let y = f64::from(point.y);
    x >= rect.left() && x < rect.right() && y >= rect.top() && y < rect.bottom()
}

struct PointWindowCollector {
    point: POINT,
    target: Option<(HWND, u32, Rect)>,
    reject_shell: bool,
    blocked_by_shell: bool,
}

extern "system" fn collect_window_at_point(hwnd: HWND, _data: LPARAM) -> BOOL {
    POINT_WINDOW_COLLECTOR.with_borrow_mut(|slot| {
        let Some(collector) = slot.as_mut() else {
            return BOOL(0);
        };
        if collector.target.is_none()
            && !collector.blocked_by_shell
            && window_bounds(hwnd)
                .is_some_and(|bounds| native_point_in_rect(collector.point, bounds))
        {
            if collector.reject_shell
                && class_name_is_shell_surface(hwnd)
                && super::native::is_window_visible(hwnd)
            {
                collector.blocked_by_shell = true;
            } else if let Some(target) = scannable_target(hwnd) {
                collector.target = Some(target);
            }
        }
        BOOL(1)
    })
}

pub(super) fn movable_focused_window() -> Option<(HWND, u32, Rect)> {
    let foreground = super::native::foreground_window();
    ordinary_window_target(foreground, false).filter(|(root, _, _)| *root == foreground)
}

pub(super) fn movable_window_under_pointer(
    cursor: crate::api::geometry::Point,
) -> Result<Option<(HWND, u32, Rect)>, String> {
    let hit = normalize_root_owner(super::native::window_from_point(POINT {
        x: cursor.x.round() as i32,
        y: cursor.y.round() as i32,
    }));
    // Do not fall through taskbars or the desktop to an application behind them.
    if class_name_is_shell_surface(hit) || hit == super::native::desktop_window() {
        return Ok(None);
    }
    window_under_pointer_with_shell_filter(true, cursor)
}

fn window_under_pointer() -> Result<Option<(HWND, u32, Rect)>, String> {
    window_under_pointer_with_shell_filter(false, super::input::cursor_position()?)
}

fn window_under_pointer_with_shell_filter(
    reject_shell: bool,
    cursor: crate::api::geometry::Point,
) -> Result<Option<(HWND, u32, Rect)>, String> {
    let point = POINT {
        x: cursor.x.round() as i32,
        y: cursor.y.round() as i32,
    };
    if let Some(target) = scannable_target(super::native::window_from_point(point)) {
        return Ok(Some(target));
    }

    POINT_WINDOW_COLLECTOR.with_borrow_mut(|slot| {
        *slot = Some(PointWindowCollector {
            point,
            target: None,
            reject_shell,
            blocked_by_shell: false,
        })
    });
    let enumeration = super::native::enum_windows(Some(collect_window_at_point), LPARAM(0))
        .map_err(|error| format!("cannot resolve the window under the pointer: {error}"));
    let target = POINT_WINDOW_COLLECTOR
        .with_borrow_mut(Option::take)
        .and_then(|collector| collector.target);
    enumeration?;
    Ok(target)
}

thread_local! {
    static MONITOR_COLLECTOR: RefCell<SmallVec<[HMONITOR; 4]>> = RefCell::new(SmallVec::new());
    static THREAD_WINDOW_COLLECTOR: RefCell<Option<ThreadWindowCollector>> = const { RefCell::new(None) };
    static Z_ORDER_COLLECTOR: RefCell<Option<ZOrderCollector>> = const { RefCell::new(None) };
    static POINT_WINDOW_COLLECTOR: RefCell<Option<PointWindowCollector>> = const { RefCell::new(None) };
}

extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    _data: LPARAM,
) -> BOOL {
    MONITOR_COLLECTOR.with_borrow_mut(|monitors| monitors.push(monitor));
    BOOL(1)
}

fn monitors_intersecting(hwnd: HWND) -> Result<SmallVec<[HMONITOR; 4]>, String> {
    let Some(bounds) = window_bounds(hwnd) else {
        return Ok(SmallVec::new());
    };
    let clip = native_rect(bounds);
    MONITOR_COLLECTOR.with_borrow_mut(|monitors| monitors.clear());
    // SAFETY: the callback ABI matches and the collector pointer remains valid
    // for the complete synchronous enumeration.
    let completed = unsafe {
        EnumDisplayMonitors(None, Some(&clip), Some(collect_monitor), LPARAM(0)).as_bool()
    };
    let monitors = MONITOR_COLLECTOR.with_borrow_mut(std::mem::take);
    completed
        .then_some(monitors)
        .ok_or_else(|| "cannot enumerate monitors intersecting the scan window".to_string())
}

fn is_owned_by(hwnd: HWND, foreground: HWND) -> bool {
    hwnd != foreground && normalize_root_owner(hwnd) == foreground
}

fn popup_relationship_is_scannable(
    has_popup_style: bool,
    owned_by_foreground: bool,
    shares_foreground_monitor: bool,
) -> bool {
    has_popup_style && (owned_by_foreground || shares_foreground_monitor)
}

struct ThreadWindowCollector {
    foreground: HWND,
    foreground_monitors: SmallVec<[HMONITOR; 4]>,
    windows: SmallVec<[HWND; MAX_SCAN_WINDOWS]>,
}

extern "system" fn collect_thread_window(hwnd: HWND, _data: LPARAM) -> BOOL {
    THREAD_WINDOW_COLLECTOR.with_borrow_mut(|slot| {
        let Some(collector) = slot.as_mut() else {
            return BOOL(0);
        };
        if hwnd == collector.foreground
            || !super::native::is_window_visible(hwnd)
            || super::native::is_window_iconic(hwnd)
            || is_cloaked(hwnd)
        {
            return BOOL(1);
        }

        let has_popup_style = super::native::window_long(hwnd, GWL_STYLE) as u32 & WS_POPUP.0 != 0;
        let owned = is_owned_by(hwnd, collector.foreground);
        let shares_monitor = window_bounds(hwnd).is_some_and(|bounds| {
            let rect = native_rect(bounds);
            // SAFETY: `rect` is initialized and lives for the synchronous monitor
            // lookup; the returned HMONITOR is borrowed.
            let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
            !monitor.is_invalid() && collector.foreground_monitors.contains(&monitor)
        });
        if collector.windows.len() < MAX_SCAN_WINDOWS
            && popup_relationship_is_scannable(has_popup_style, owned, shares_monitor)
        {
            collector.windows.push(hwnd);
        }
        BOOL(1)
    })
}

fn foreground_and_popup_windows(
    foreground: HWND,
) -> Result<SmallVec<[HWND; MAX_SCAN_WINDOWS]>, String> {
    let mut windows = SmallVec::new();
    windows.push(foreground);
    let collector = ThreadWindowCollector {
        foreground,
        foreground_monitors: monitors_intersecting(foreground)?,
        windows,
    };
    THREAD_WINDOW_COLLECTOR.with_borrow_mut(|slot| *slot = Some(collector));
    let thread_id = super::native::window_thread_process_id(foreground, None);
    if thread_id != 0 {
        // SAFETY: callback ABI and collector pointer are valid for the complete
        // synchronous enumeration of this live UI thread.
        let completed = unsafe {
            EnumThreadWindows(thread_id, Some(collect_thread_window), LPARAM(0)).as_bool()
        };
        if !completed {
            THREAD_WINDOW_COLLECTOR.with_borrow_mut(|slot| *slot = None);
            return Err("cannot enumerate popup windows for the foreground thread".into());
        }
    }
    Ok(THREAD_WINDOW_COLLECTOR
        .with_borrow_mut(Option::take)
        .map_or_else(SmallVec::new, |collector| collector.windows))
}

struct ZOrderCollector {
    candidates: SmallVec<[HWND; MAX_SCAN_WINDOWS]>,
    full_screen: bool,
    scan_bounds: Rect,
    screen_bounds: SmallVec<[Rect; 4]>,
    own_process_id: u32,
    scan_windows: InlineScanWindows,
    occluders: InlineOccluders,
}

extern "system" fn collect_z_order_window(hwnd: HWND, _data: LPARAM) -> BOOL {
    Z_ORDER_COLLECTOR.with_borrow_mut(|slot| {
        let Some(collector) = slot.as_mut() else {
            return BOOL(0);
        };
        if !super::native::is_window_visible(hwnd)
            || super::native::is_window_iconic(hwnd)
            || is_cloaked(hwnd)
        {
            return BOOL(1);
        }
        let click_through =
            super::native::window_long(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0;
        if click_through {
            return BOOL(1);
        }
        let Some(bounds) = window_bounds(hwnd) else {
            return BOOL(1);
        };
        let Some(bounds_in_scan) = bounds.intersect(&collector.scan_bounds) else {
            return BOOL(1);
        };

        if crate::platform::common::window_visibility::visible_part(
            bounds_in_scan,
            collector.scan_bounds,
            &collector.occluders,
            &collector.screen_bounds,
        )
        .is_none()
        {
            return BOOL(1);
        }
        let candidate = (collector.full_screen || collector.scan_windows.len() < MAX_SCAN_WINDOWS)
            && (collector.candidates.contains(&hwnd)
                || collector.full_screen
                    && !class_name_is_shell_surface(hwnd)
                    && scannable_target(hwnd).is_some());
        if candidate {
            collector.scan_windows.push(ScanWindow {
                hwnd: hwnd.0 as isize,
                bounds: bounds_in_scan,
                occluder_end: collector.occluders.len(),
            });
        }

        let mut process_id = 0;
        super::native::window_thread_process_id(hwnd, Some(&mut process_id));
        // Our click-through overlay was already skipped above. Ignore any other
        // helper/tray HWND owned by this process so it cannot hide application UI.
        if candidate || process_id != collector.own_process_id {
            collector.occluders.push(bounds_in_scan);
        }
        BOOL(1)
    })
}

fn scan_windows_in_z_order(
    foreground: HWND,
    scan_bounds: Rect,
    screen_bounds: &[Rect],
) -> Result<(InlineScanWindows, InlineOccluders), String> {
    let full_screen = foreground.is_invalid();
    let candidates = if full_screen {
        SmallVec::new()
    } else {
        foreground_and_popup_windows(foreground)?
    };
    let collector = ZOrderCollector {
        candidates,
        full_screen,
        scan_bounds,
        screen_bounds: SmallVec::from_slice(screen_bounds),
        own_process_id: std::process::id(),
        scan_windows: SmallVec::new(),
        occluders: SmallVec::new(),
    };
    Z_ORDER_COLLECTOR.with_borrow_mut(|slot| *slot = Some(collector));
    let enumeration = super::native::enum_windows(Some(collect_z_order_window), LPARAM(0))
        .map_err(|error| format!("cannot enumerate top-level windows: {error}"));
    let collector = Z_ORDER_COLLECTOR
        .with_borrow_mut(Option::take)
        .ok_or_else(|| "top-level window collector disappeared".to_string())?;
    enumeration?;
    Ok((collector.scan_windows, collector.occluders))
}

pub(super) fn build_scan_plan(
    mut request: UiScanRequest,
) -> Result<Option<Arc<WindowsScanPlan>>, String> {
    let pointer = super::input::cursor_position().ok();
    let target = request.scope.resolve_window(|source| match source {
        crate::api::UiScanScope::Window => window_under_pointer().ok().flatten(),
        crate::api::UiScanScope::Active => scannable_target(super::native::foreground_window()),
        crate::api::UiScanScope::Screen | crate::api::UiScanScope::All => None,
    });
    let Some(target) = target else {
        if request.scope != crate::api::UiScanScope::All {
            request.scope = crate::api::UiScanScope::Screen;
        }
        let bounds = request
            .bounds
            .ok_or("screen scan requires display bounds")?;
        let (mut windows, occluders) =
            scan_windows_in_z_order(HWND::default(), bounds, &request.screen_bounds)?;
        let priority = crate::platform::common::scan_priority::ScanPriority::new(
            pointer,
            occluders
                .iter()
                .copied()
                .find(|r| pointer.is_some_and(|p| r.contains(&p))),
        );
        // Each window keeps its original occluder prefix even after reordering.
        priority.sort(&mut windows, |w| w.bounds);
        return Ok(Some(Arc::new(WindowsScanPlan {
            request,
            priority,
            target_hwnd: 0,
            target_process_id: 0,
            target_bounds: bounds,
            activate: false,
            scan_bounds: bounds,
            windows,
            occluders,
        })));
    };
    let (target_hwnd, target_process_id, target_bounds) = target.window;
    // The mode bounds identify the pointer's display. Use them to discover
    // owned popups which can extend beyond the root-owner rectangle, but ignore
    // stale bounds after a cross-display pointer move between mode dispatch and
    // native submission.
    let enumeration_bounds = request
        .bounds
        .filter(|requested| requested.intersect(&target_bounds).is_some())
        .unwrap_or(target_bounds);
    let (mut windows, occluders) =
        scan_windows_in_z_order(target_hwnd, enumeration_bounds, &request.screen_bounds)?;
    // A live target can be omitted transiently while its z-order changes. The
    // resolved root can be reused only if it still has an uncovered region.
    if windows.is_empty()
        && let Some(bounds) = target_bounds.intersect(&enumeration_bounds)
        && crate::platform::common::window_visibility::visible_part(
            bounds,
            enumeration_bounds,
            &occluders,
            &request.screen_bounds,
        )
        .is_some()
    {
        windows.push(ScanWindow {
            hwnd: target_hwnd.0 as isize,
            bounds,
            occluder_end: occluders.len(),
        });
    }
    let scan_bounds = windows
        .iter()
        .map(|window| window.bounds)
        .reduce(|left, right| left.union(&right))
        .unwrap_or(target_bounds);
    let priority =
        crate::platform::common::scan_priority::ScanPriority::new(pointer, Some(target_bounds));
    priority.sort(&mut windows, |w| w.bounds);
    Ok(Some(Arc::new(WindowsScanPlan {
        request,
        priority,
        target_hwnd: target_hwnd.0 as isize,
        target_process_id,
        target_bounds,
        activate: target.activate,
        scan_bounds,
        windows,
        occluders,
    })))
}

fn stream_scan(
    automation: &IUIAutomation,
    query_plan: &UiaQueryPlan,
    job: &ScanJob,
    shared: &SharedQueue,
) -> Result<UiScanStatus, String> {
    let hwnd = job.request.target_hwnd();
    if hwnd.is_invalid()
        && !matches!(
            job.request.scope,
            crate::api::UiScanScope::Screen | crate::api::UiScanScope::All
        )
    {
        return Ok(UiScanStatus::Success);
    }
    let (cache, condition, provider_filters_interactive, subtree) =
        query_plan.condition(job.request.clickable_only);
    let mut allowed = control_types_for(&job.request.roles);
    if allowed.is_empty() {
        allowed.extend(DEFAULT_CONTROL_TYPES);
    }
    let scan_bounds = job.request.scan_bounds();
    let deadline =
        Instant::now() + Duration::from_millis(u64::from(scan_timeout_ms(job.request.timeout_ms)));
    let mut deduper = NativeTargetDeduper::new(job.request.vision.merge_iou_threshold);
    let mut visited_count = 0usize;
    let mut queried_window = false;
    let mut provider_timed_out = false;
    let mut terminal_status = UiScanStatus::Success;

    // One worker completes windows in order. The optional second worker only
    // offers first controls from the other windows; neither waits for the other.
    // Two simultaneous bulk calls compete inside UIA and delay both windows.
    let preview_only = matches!(job.work, ScanWork::Preview(_));
    // Display plans check every HWND at once. Fusion validates that snapshot
    // before publication; do not repeat its full walk every 32 cached nodes.
    // Keep the existing per-window sampling for Window and Active requests.
    let sample_window_context = !matches!(
        job.request.scope,
        crate::api::UiScanScope::Screen | crate::api::UiScanScope::All
    );
    for (window_index, window) in job
        .request
        .windows()
        .iter()
        .enumerate()
        .skip(usize::from(preview_only))
    {
        if !context_is_current(shared, job.generation, &job.request) {
            return Ok(UiScanStatus::ContextChanged);
        }
        if Instant::now() >= deadline {
            terminal_status = UiScanStatus::TimedOut;
            break;
        }

        // SAFETY: the HWND is live for this iteration and `cache` belongs to
        // the same automation instance and MTA thread.
        let root = match unsafe { automation.ElementFromHandleBuildCache(window.hwnd(), cache) } {
            Ok(root) => root,
            Err(error) => {
                provider_timed_out |= is_timeout_error(&error);
                // The complete worker reports the same window failure. An
                // optional preview must not duplicate that warning.
                if !preview_only {
                    crate::report_warning!(
                        "windows-uia",
                        "cannot inspect popup/top-level window {:?}; continuing: {error}",
                        window.hwnd()
                    );
                }
                continue;
            }
        };
        let mut publish = |element: &IUIAutomationElement| {
            if let Some(mut target) = target_from_element(
                element,
                &job.request,
                &allowed,
                scan_bounds,
                provider_filters_interactive,
            ) && let Some(visible) = crate::platform::common::window_visibility::visible_part(
                target.rect,
                window.bounds,
                job.request.window_occluders(window),
                &job.request.screen_bounds,
            ) {
                target.rect = visible;
                if deduper.insert(&target) {
                    job.publish(vec![target]);
                }
            }
        };
        if preview_only || window_index == 0 {
            // A whole-window cache can block behind hundreds of provider calls.
            // Publish its first usable control without waiting for that cache;
            // the normal bulk query below still delivers and validates all UI.
            // Window/Active need this too: provisional contours wait for UIA
            // coverage, while this confirmed semantic target can stream now.
            // SAFETY: root, condition and cache belong to this worker's MTA and
            // remain live through the bounded, read-only COM call.
            let first =
                unsafe { root.FindFirstBuildCache(TreeScope_Descendants, condition, cache) };
            // The optional query may be unsupported or empty. The full query
            // remains authoritative for errors as well as result completeness.
            if !context_is_current(shared, job.generation, &job.request) {
                return Ok(UiScanStatus::ContextChanged);
            }
            if Instant::now() >= deadline {
                terminal_status = UiScanStatus::TimedOut;
                break;
            }
            if let Ok(first) = first {
                publish(&first);
            }
        }
        if preview_only {
            job.complete_region(window.bounds);
            continue;
        }
        // Fetch the filtered subtree once, then stream cached descendants in
        // preorder. This never walks the live provider one child at a time.
        // Providers without subtree support retain the original bulk query.
        let mut elements = match CachedDescendants::query(&root, condition, cache, subtree, || {
            Instant::now() < deadline && context_is_current(shared, job.generation, &job.request)
        }) {
            Ok(elements) => elements,
            Err(error) => {
                provider_timed_out |= is_timeout_error(&error);
                crate::report_warning!(
                    "windows-uia",
                    "cannot query UIA descendants for {:?}; continuing: {error}",
                    window.hwnd()
                );
                continue;
            }
        };
        queried_window = true;
        while let Some(element) = elements
            .next()
            .map_err(|error| format!("cannot read cached UIA descendant: {error}"))?
        {
            visited_count += 1;
            // Check the cheap generation on every node. Window/Active retain
            // their native sampling; fusion validates all scopes on publish.
            if !is_current(shared, job.generation)
                || sample_window_context
                    && visited_count.is_multiple_of(32)
                    && !job.request.target_is_current()
            {
                return Ok(UiScanStatus::ContextChanged);
            }
            if Instant::now() >= deadline {
                terminal_status = UiScanStatus::TimedOut;
                break;
            }

            publish(&element);
        }
        if terminal_status == UiScanStatus::TimedOut {
            break;
        }
        job.complete_region(window.bounds);
    }
    if preview_only {
        return Ok(terminal_status);
    }
    if !queried_window {
        if job.request.windows().is_empty() {
            return Ok(UiScanStatus::Success);
        }
        if provider_timed_out || terminal_status == UiScanStatus::TimedOut {
            return Ok(UiScanStatus::TimedOut);
        }
        return Err("cannot inspect any target or popup UIA window".into());
    }
    if provider_timed_out && terminal_status == UiScanStatus::Success {
        terminal_status = UiScanStatus::TimedOut;
    }
    if !context_is_current(shared, job.generation, &job.request) {
        return Ok(UiScanStatus::ContextChanged);
    }
    Ok(terminal_status)
}

fn create_cache_request(
    automation: &IUIAutomation,
    provider_filters_interactive: bool,
) -> Result<IUIAutomationCacheRequest, String> {
    // SAFETY: `automation` is live on its owning MTA and returns an owned cache
    // request interface.
    let cache = unsafe { automation.CreateCacheRequest() }
        .map_err(|error| format!("cannot create UIA cache request: {error}"))?;
    // The interactive provider condition already guarantees enabled, onscreen
    // and actionable. Re-reading these through the remote cache adds provider
    // work per element; local filtering still requests the complete property set.
    for property in [
        UIA_BoundingRectanglePropertyId,
        UIA_ControlTypePropertyId,
        UIA_NamePropertyId,
    ]
    .into_iter()
    .chain(
        [
            UIA_IsEnabledPropertyId,
            UIA_IsKeyboardFocusablePropertyId,
            UIA_IsOffscreenPropertyId,
        ]
        .into_iter()
        .filter(|_| !provider_filters_interactive),
    ) {
        // SAFETY: every property id is a documented UIA property and `cache`
        // remains live on its owning MTA thread.
        unsafe { cache.AddProperty(property) }
            .map_err(|error| format!("cannot configure UIA property cache: {error}"))?;
    }
    Ok(cache)
}

/// trees, while the Rust-side role filter still honours user configuration.
fn create_interactive_condition(
    automation: &IUIAutomation,
) -> Result<IUIAutomationCondition, String> {
    let true_value = VARIANT::from(true);
    let false_value = VARIANT::from(false);
    let focusable = property_condition(
        automation,
        UIA_IsKeyboardFocusablePropertyId,
        &true_value,
        "keyboard-focusable",
    )?;
    let invokable = property_condition(
        automation,
        UIA_IsInvokePatternAvailablePropertyId,
        &true_value,
        "invoke",
    )?;
    let button = property_condition(
        automation,
        UIA_ControlTypePropertyId,
        &VARIANT::from(50000_i32),
        "button",
    )?;
    let expandable = property_condition(
        automation,
        UIA_IsExpandCollapsePatternAvailablePropertyId,
        &true_value,
        "expand/collapse",
    )?;
    let toggle = property_condition(
        automation,
        UIA_IsTogglePatternAvailablePropertyId,
        &true_value,
        "toggle",
    )?;
    let selection = property_condition(
        automation,
        UIA_IsSelectionItemPatternAvailablePropertyId,
        &true_value,
        "selection",
    )?;
    let enabled = property_condition(automation, UIA_IsEnabledPropertyId, &true_value, "enabled")?;
    let onscreen = property_condition(
        automation,
        UIA_IsOffscreenPropertyId,
        &false_value,
        "onscreen",
    )?;

    let mut interactive = or_condition(automation, &focusable, &invokable, "interactive")?;
    for extra in [&button, &expandable, &toggle, &selection] {
        interactive = or_condition(automation, &interactive, extra, "interactive")?;
    }
    let enabled_and_visible = and_condition(automation, &enabled, &onscreen, "visibility")?;
    and_condition(automation, &enabled_and_visible, &interactive, "final UIA")
}

fn property_condition(
    automation: &IUIAutomation,
    property: UIA_PROPERTY_ID,
    value: &VARIANT,
    context: &str,
) -> Result<IUIAutomationCondition, String> {
    // SAFETY: the property id and VARIANT are initialized UIA values; the
    // returned COM condition is independently reference counted.
    unsafe { automation.CreatePropertyCondition(property, value) }
        .map_err(|error| format!("{context} condition failed: {error}"))
}

fn or_condition(
    automation: &IUIAutomation,
    left: &IUIAutomationCondition,
    right: &IUIAutomationCondition,
    context: &str,
) -> Result<IUIAutomationCondition, String> {
    // SAFETY: both conditions are live COM interfaces from this automation
    // instance and remain borrowed for the complete call.
    unsafe { automation.CreateOrCondition(left, right) }
        .map_err(|error| format!("{context} condition failed: {error}"))
}

fn and_condition(
    automation: &IUIAutomation,
    left: &IUIAutomationCondition,
    right: &IUIAutomationCondition,
    context: &str,
) -> Result<IUIAutomationCondition, String> {
    // SAFETY: both conditions are live COM interfaces from this automation
    // instance and remain borrowed for the complete call.
    unsafe { automation.CreateAndCondition(left, right) }
        .map_err(|error| format!("{context} condition failed: {error}"))
}

const DEFAULT_CONTROL_TYPES: [i32; 17] = [
    50000, 50002, 50003, 50004, 50005, 50006, 50007, 50011, 50013, 50015, 50016, 50019, 50020,
    50024, 50029, 50031, 50035,
];

fn target_from_element(
    element: &IUIAutomationElement,
    request: &UiScanRequest,
    allowed: &[i32],
    within: Rect,
    provider_filters_interactive: bool,
) -> Option<UiTarget> {
    // The bulk query already populated this element. Read cached properties
    // directly: refreshing each element would repeat provider calls and could
    // observe values from a different snapshot or an element that disappeared.
    let cached = super::native::CachedElement::new(element);
    let control_type = cached.control_type().ok()?.0;
    // Windows applications often expose custom controls with a generic UIA
    // control type. Their interaction pattern is more reliable than the type,
    // and also lets shared macOS-oriented role lists work on Windows.
    if !allowed.contains(&control_type)
        && !provider_filters_interactive
        && !cached.is_focusable().is_ok_and(|value| value.as_bool())
    {
        return None;
    }
    // Query only predicates that can still reject this cached node. The
    // provider's interactive condition already guarantees both properties.
    if !provider_filters_interactive
        && ((request.visible_only && cached.is_offscreen().is_ok_and(|value| value.as_bool()))
            || (request.clickable_only && cached.is_enabled().is_ok_and(|value| !value.as_bool())))
    {
        return None;
    }
    let raw_rect = cached.bounds().ok()?;
    let rect = Rect::new(
        raw_rect.left as f64,
        raw_rect.top as f64,
        (raw_rect.right - raw_rect.left) as f64,
        (raw_rect.bottom - raw_rect.top) as f64,
    );
    if !rect_is_usable(&rect, within) {
        return None;
    }
    let name = cached
        .name()
        .map(|name| String::from_utf16_lossy(&name))
        .unwrap_or_default();
    Some(to_target(rect, name, control_type))
}

/// Map semantic roles to UIA control type ids.
pub fn control_types_for(semantic_roles: &[String]) -> Vec<i32> {
    let mut out = Vec::new();
    for role in semantic_roles {
        let normalized = role.trim().to_ascii_lowercase();
        if let Some(raw) = normalized.strip_prefix("uia:") {
            if let Ok(id) = raw.parse::<i32>() {
                out.push(id);
            }
            continue;
        }
        // AX/AT-SPI entries belong to other platforms. Ignoring them here is
        // intentional; an all-native foreign list falls back to Windows's
        // default control set in stream_scan.
        if normalized.starts_with("ax:") || normalized.starts_with("atspi:") {
            continue;
        }
        if normalized.contains(':') {
            continue;
        }
        out.extend(match normalized.as_str() {
            "button" | "toolbar_button" => &[50000][..],
            "menu_button" | "popup_button" => &[50031, 50000],
            "combo_box" => &[50003],
            "link" => &[50005],
            "checkbox" | "switch" => &[50002],
            "radio" => &[50013],
            "text_field" | "text_area" | "search_field" => &[50004],
            "slider" => &[50015],
            "stepper" => &[50016],
            "tab" => &[50019],
            "menu_item" => &[50011],
            "menubar_item" => &[50010],
            "cell" => &[50029, 50035],
            "list_item" => &[50007],
            "row" => &[50029],
            "tree_item" => &[50024],
            "image" => &[50006],
            "static_text" | "heading" => &[50020],
            "calendar" => &[50001],
            _ => &[],
        });
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub fn semantic_role_for(control_type: i32) -> SemanticRole {
    match control_type {
        50000 => SemanticRole::Button,
        50001 => SemanticRole::Calendar,
        50002 => SemanticRole::Checkbox,
        50003 => SemanticRole::ComboBox,
        50004 => SemanticRole::TextField,
        50005 => SemanticRole::Link,
        50006 => SemanticRole::Image,
        50007 => SemanticRole::ListItem,
        50010 => SemanticRole::MenubarItem,
        50011 => SemanticRole::MenuItem,
        50013 => SemanticRole::Radio,
        50015 => SemanticRole::Slider,
        50016 => SemanticRole::Stepper,
        50019 => SemanticRole::Tab,
        50020 => SemanticRole::StaticText,
        50024 => SemanticRole::TreeItem,
        50029 => SemanticRole::Row,
        50031 => SemanticRole::MenuButton,
        50035 => SemanticRole::Cell,
        _ => SemanticRole::Unknown,
    }
}

pub fn to_target(rect: Rect, name: String, control_type: i32) -> UiTarget {
    UiTarget {
        details: None,
        rect,
        name,
        role: semantic_role_for(control_type),
    }
}

#[cfg(test)]
pub fn is_usable(target: &UiTarget, within: Rect) -> bool {
    rect_is_usable(&target.rect, within)
}

fn rect_is_usable(rect: &Rect, within: Rect) -> bool {
    rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
        && rect.width >= 2.0
        && rect.height >= 2.0
        && !(rect.width >= within.width && rect.height >= within.height)
        && within.intersect(rect).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::command::{UiScanStrategy, VisionOptions};
    use stats_alloc::{INSTRUMENTED_SYSTEM, Region};

    #[test]
    fn unused_worker_cancels_old_work_but_a_stale_id_does_not_cancel_current_work() {
        use crate::platform::common::{event_queue, scan_fusion, scan_mailbox};

        let worker = UiAutomationWorker {
            shared: Arc::new(SharedQueue::default()),
            thread_id: Arc::new(AtomicU32::new(0)),
            worker: None,
        };
        worker.shared.state.lock().unwrap().active = Some((7, 11));
        worker.shared.latest_generation.store(11, Ordering::Release);
        worker.cancel(Some(6));
        assert_eq!(worker.shared.latest_generation.load(Ordering::Acquire), 11);
        worker.cancel(None);
        assert_eq!(worker.shared.latest_generation.load(Ordering::Acquire), 0);

        let output = Arc::new(scan_mailbox::ScanMailbox::default());
        let generation = output.begin(8);
        let mut fusion_worker = scan_fusion::Worker::default();
        let fusion = fusion_worker.prepare(generation).unwrap();
        let plan = test_scan_plan(UiScanRequest {
            id: 8,
            scope: crate::api::UiScanScope::All,
            bounds: Some(Rect::new(0.0, 0.0, 1920.0, 1080.0)),
            screen_bounds: Vec::new(),
            roles: Vec::new(),
            max_depth: 8,
            timeout_ms: 1000,
            visible_only: true,
            clickable_only: true,
            strategy: UiScanStrategy::AxTree,
            vision: VisionOptions::default(),
            app: None,
        });
        let (events, _receiver) = event_queue::channel();
        let session = super::super::ui_scan::ScanSession::test(
            Arc::clone(&plan),
            generation,
            1,
            output,
            super::super::EventSender::without_wake(events),
            &fusion,
        );
        let source = session.source("UI Automation");
        worker
            .submit(
                Arc::clone(&plan),
                generation,
                ScanWork::Preview(source.sink()),
            )
            .unwrap();
        worker.cancel(Some(7));
        assert_eq!(
            worker.shared.latest_generation.load(Ordering::Acquire),
            generation,
            "cancelling the old active job must preserve the newer queued generation"
        );
        assert_eq!(
            worker
                .shared
                .state
                .lock()
                .unwrap()
                .pending
                .as_ref()
                .unwrap()
                .request
                .id,
            8
        );
        worker.cancel(Some(8));
        assert_eq!(worker.shared.latest_generation.load(Ordering::Acquire), 0);
        assert!(worker.shared.state.lock().unwrap().pending.is_none());
        worker.request_stop();
        assert!(worker.shared.stopping.load(Ordering::Acquire));
        assert!(next_job(&worker.shared).is_none());
        assert!(
            worker
                .submit(plan, generation, ScanWork::Preview(source.sink()))
                .is_err()
        );
        source.finish(UiScanStatus::Success);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn terminal_scan_retires_pending_native_work() -> Result<(), String> {
        use crate::api::{Backend, BackendEvent};

        let mut backend = super::super::WindowsBackend::new()?;
        backend.pending.clear();
        let shared = Arc::new(SharedQueue::default());
        backend.ui_automation.push(UiAutomationWorker {
            shared: Arc::clone(&shared),
            thread_id: Arc::new(AtomicU32::new(0)),
            worker: None,
        });
        for (index, status) in [
            UiScanStatus::Success,
            UiScanStatus::TimedOut,
            UiScanStatus::ContextChanged,
            UiScanStatus::Failed("provider failed".into()),
        ]
        .into_iter()
        .enumerate()
        {
            let id = 73 + index as u64 * 2;
            let generation = backend.scan_mailbox.begin(id);
            shared.state.lock().unwrap().active = Some((id, generation));
            shared
                .latest_generation
                .store(generation, Ordering::Release);
            backend.scan_mailbox.publish(
                generation,
                id,
                vec![target(20.0, 20.0, "preview", SemanticRole::Button)],
                UiScanStatus::Partial,
            );
            assert!(
                matches!(backend.try_event()?, Some(BackendEvent::UiScanned(result))
                if result.status == UiScanStatus::Partial)
            );
            assert_eq!(shared.latest_generation.load(Ordering::Acquire), generation);

            backend
                .scan_mailbox
                .publish(generation, id, Vec::new(), status.clone());
            assert!(
                matches!(backend.try_event()?, Some(BackendEvent::UiScanned(result))
                if result.status == status)
            );
            assert_eq!(shared.latest_generation.load(Ordering::Acquire), 0);

            let next = backend.scan_mailbox.begin(id + 1);
            shared.state.lock().unwrap().active = Some((id + 1, next));
            shared.latest_generation.store(next, Ordering::Release);
            backend.cancel_ui_scan(id)?;
            assert_eq!(shared.latest_generation.load(Ordering::Acquire), next);
            backend.cancel_ui_scan(id + 1)?;
            assert_eq!(shared.latest_generation.load(Ordering::Acquire), 0);
        }
        backend.shutdown()
    }

    #[test]
    fn optional_preview_neither_completes_the_scan_nor_overrides_its_terminal_status() {
        use crate::platform::common::{event_queue, scan_fusion, scan_mailbox};
        for complete_first in [false, true] {
            for status in [
                UiScanStatus::Success,
                UiScanStatus::TimedOut,
                UiScanStatus::Failed("provider failed".into()),
            ] {
                let mailbox = Arc::new(scan_mailbox::ScanMailbox::default());
                let generation = mailbox.begin(7);
                let plan = test_scan_plan(UiScanRequest {
                    id: 7,
                    scope: crate::api::UiScanScope::All,
                    bounds: Some(Rect::new(0.0, 0.0, 1920.0, 1080.0)),
                    screen_bounds: Vec::new(),
                    roles: Vec::new(),
                    max_depth: 8,
                    timeout_ms: 1000,
                    visible_only: true,
                    clickable_only: true,
                    strategy: UiScanStrategy::AxTree,
                    vision: VisionOptions::default(),
                    app: None,
                });
                let mut worker = scan_fusion::Worker::default();
                let fusion = worker.prepare(generation).unwrap();
                let (events, _) = event_queue::channel();
                let session = super::super::ui_scan::ScanSession::test(
                    Arc::clone(&plan),
                    generation,
                    1,
                    Arc::clone(&mailbox),
                    super::super::EventSender::without_wake(events),
                    &fusion,
                );
                let source = session.source("complete UIA");
                let preview = ScanJob {
                    request: Arc::clone(&plan),
                    generation,
                    work: ScanWork::Preview(source.sink()),
                };
                let complete = ScanJob {
                    request: plan,
                    generation,
                    work: ScanWork::Complete(source),
                };
                let item = target(20.0, 20.0, "preview", SemanticRole::Button);
                if complete_first {
                    complete.finish(status.clone());
                    session.flush();
                    assert_eq!(mailbox.take().unwrap().status, status);
                    preview.publish(vec![item]);
                    preview.finish(UiScanStatus::Success);
                    session.flush();
                    assert!(
                        mailbox.take().is_none(),
                        "late preview cannot reopen a finished scan"
                    );
                } else {
                    preview.publish(vec![item.clone()]);
                    session.flush();
                    let first = mailbox.take().unwrap();
                    assert_eq!(first.status, UiScanStatus::Partial);
                    assert_eq!(first.targets, vec![item]);
                    preview.finish(UiScanStatus::Success);
                    session.flush();
                    assert!(
                        mailbox.take().is_none(),
                        "a preview is not an authoritative completion"
                    );
                    complete.finish(status.clone());
                    session.flush();
                    assert_eq!(mailbox.take().unwrap().status, status);
                }
                worker
                    .stop_until(Instant::now() + Duration::from_secs(5))
                    .unwrap();
            }
        }
    }

    #[test]
    fn visible_target_prefers_owner_and_only_queries_parent_on_fallback() {
        let child = HWND(std::ptr::dangling_mut());
        let owner = HWND(2usize as *mut _);
        let mut queries = Vec::new();
        assert_eq!(
            visible_target_root_with(
                child,
                |_| owner,
                |_| panic!("visible owner needs no parent query"),
                |window| {
                    queries.push(window);
                    true
                }
            ),
            Some(owner)
        );
        assert_eq!(queries, [owner]);
        assert_eq!(
            visible_target_root_with(HWND::default(), |_| panic!(), |_| panic!(), |_| panic!()),
            None
        );
        assert_eq!(
            visible_target_root_with(owner, |_| owner, |_| panic!(), |_| false),
            None
        );
    }

    #[test]
    fn invisible_owner_falls_back_to_visible_top_level_never_the_child() {
        let child = HWND(std::ptr::dangling_mut());
        let owner = HWND(2usize as *mut _);
        let top = HWND(3usize as *mut _);
        for original in [child, top] {
            let mut queries = Vec::new();
            assert_eq!(
                visible_target_root_with(
                    original,
                    |_| owner,
                    |_| top,
                    |window| {
                        queries.push(window);
                        window == top
                    }
                ),
                Some(top)
            );
            assert_eq!(queries, [owner, top]);
            // Hidden/cloaked top-level windows remain excluded.
            assert_eq!(
                visible_target_root_with(original, |_| owner, |_| top, |_| false),
                None
            );
        }
        assert_eq!(
            visible_target_root_with(child, |_| owner, |_| owner, |_| false),
            None
        );
        assert_eq!(
            visible_target_root_with(child, |_| owner, |_| HWND::default(), |_| false),
            None
        );
    }

    #[test]
    #[ignore = "creates disposable owned native windows without activating them"]
    fn native_visible_window_with_hidden_owner_preserves_top_level_identity() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SW_SHOWNOACTIVATE, ShowWindow, WS_CAPTION, WS_CHILD,
            WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_THICKFRAME, WS_VISIBLE,
        };
        use windows::core::w;
        struct Owned(HWND);
        impl Drop for Owned {
            fn drop(&mut self) {
                // SAFETY: only destroys the window created on this test thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        // SAFETY: standard system class, no custom callback or retained Rust data;
        // all windows belong to this thread and are released in reverse order.
        let owner = Owned(
            unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("KeySteer hidden owner probe"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    80,
                    80,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap(),
        );
        // SAFETY: owner remains live; NOACTIVATE avoids changing the user's focus.
        let top = Owned(
            unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("KeySteer owned window probe"),
                    WS_POPUP | WS_CAPTION | WS_THICKFRAME | WS_VISIBLE,
                    0,
                    0,
                    80,
                    80,
                    Some(owner.0),
                    None,
                    None,
                    None,
                )
            }
            .unwrap(),
        );
        // SAFETY: top remains live and owns this disposable child control.
        let child = Owned(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!("child"),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    10,
                    10,
                    Some(top.0),
                    None,
                    None,
                    None,
                )
            }
            .unwrap(),
        );
        assert_eq!(normalize_root_owner(child.0), owner.0);
        assert_eq!(visible_target_root(top.0), Some(top.0));
        assert_eq!(visible_target_root(child.0), Some(top.0));
        assert_eq!(visible_target_root(owner.0), None);
        // The fallback must still pass through the ordinary self-process filter.
        assert!(ordinary_window_target(top.0, false).is_none());
        // SAFETY: show only our test owner, without taking foreground focus.
        unsafe {
            let _ = ShowWindow(owner.0, SW_SHOWNOACTIVATE);
        }
        assert_eq!(visible_target_root(top.0), Some(owner.0));
        assert_eq!(visible_target_root(child.0), Some(owner.0));
    }

    #[test]
    fn completed_com_cancellation_contexts_are_control_flow() {
        assert!(cancellation_context_is_gone(RPC_E_NO_CONTEXT));
        assert!(cancellation_context_is_gone(RPC_E_CALL_COMPLETE));
        assert!(!cancellation_context_is_gone(
            windows::Win32::Foundation::E_FAIL
        ));
    }

    #[test]
    fn snapshot_fallback_is_only_for_unsupported_operations() {
        use windows::Win32::Foundation::{
            E_FAIL, E_NOINTERFACE, E_NOTIMPL, E_POINTER, RPC_E_CALL_CANCELED,
        };
        use windows::Win32::UI::Accessibility::{UIA_E_ELEMENTNOTAVAILABLE, UIA_E_NOTSUPPORTED};

        for code in [
            E_NOINTERFACE,
            E_NOTIMPL,
            windows::core::HRESULT(UIA_E_NOTSUPPORTED as i32),
        ] {
            assert!(subtree_is_unsupported(code));
        }
        for code in [
            E_FAIL,
            E_POINTER,
            RPC_E_CALL_CANCELED,
            windows::core::HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32),
            windows::core::HRESULT(0x8013_1505u32 as i32),
            windows::core::HRESULT(0x8007_05B4u32 as i32),
            windows::core::HRESULT(0x8001_011Fu32 as i32),
        ] {
            assert!(
                !subtree_is_unsupported(code),
                "must not retry failed or cancelled provider calls"
            );
        }
    }

    fn target(x: f64, y: f64, name: &str, role: SemanticRole) -> UiTarget {
        UiTarget {
            details: None,
            rect: Rect::new(x, y, 40.0, 20.0),
            name: name.into(),
            role,
        }
    }

    #[test]
    fn semantic_roles_map_to_control_types() {
        assert_eq!(control_types_for(&["button".into()]), [50000]);
        assert_eq!(control_types_for(&["link".into()]), [50005]);
    }

    #[test]
    fn raw_ids_pass_through_and_foreign_prefixes_are_dropped() {
        assert_eq!(
            control_types_for(&[
                "uia:50042".into(),
                "ax:AXButton".into(),
                "atspi:push button".into(),
            ]),
            [50042]
        );
    }

    #[test]
    fn foreign_only_roles_trigger_windows_default_fallback() {
        let roles = vec!["ax:AXButton".into(), "atspi:push button".into()];
        assert!(control_types_for(&roles).is_empty());
        assert!(DEFAULT_CONTROL_TYPES.contains(&50000));
        assert!(DEFAULT_CONTROL_TYPES.contains(&50005));
        assert!(DEFAULT_CONTROL_TYPES.contains(&50019));
    }

    #[test]
    fn semantic_roles_are_case_and_whitespace_tolerant() {
        assert_eq!(control_types_for(&["  BUTTON  ".into()]), [50000]);
        assert_eq!(control_types_for(&["UIA:50042".into()]), [50042]);
    }

    #[test]
    fn atomic_scan_generation_cancels_stale_and_stopping_work() {
        let shared = SharedQueue::default();
        shared.latest_generation.store(7, Ordering::Release);
        assert!(is_current(&shared, 7));
        assert!(!is_current(&shared, 6));
        shared.latest_generation.store(8, Ordering::Release);
        assert!(!is_current(&shared, 7));
        shared.stopping.store(true, Ordering::Release);
        assert!(!is_current(&shared, 8));
    }

    #[test]
    fn popup_requires_an_owner_or_a_foreground_monitor() {
        assert!(popup_relationship_is_scannable(true, true, false));
        assert!(popup_relationship_is_scannable(true, false, true));
        assert!(!popup_relationship_is_scannable(true, false, false));
        assert!(!popup_relationship_is_scannable(false, true, true));
    }

    #[test]
    fn scan_timeout_is_bounded_for_plugin_requests() {
        assert_eq!(scan_timeout_ms(0), 250);
        assert_eq!(scan_timeout_ms(2_500), 2_500);
        assert_eq!(scan_timeout_ms(u64::MAX), 30_000);
    }

    #[test]
    fn timeout_configuration_is_reused_only_for_the_same_successful_value() {
        assert!(timeout_needs_configuration(None, 2_500));
        assert!(!timeout_needs_configuration(Some(2_500), 2_500));
        assert!(timeout_needs_configuration(Some(2_500), 5_000));
    }

    #[test]
    #[ignore = "microbenchmark probe; run in release with --test-threads=1"]
    fn timeout_configuration_performance_probe() {
        const WARMUP: usize = 2_000;
        const SAMPLES: usize = 20_000;
        const CALLS_PER_SAMPLE: usize = 100;

        #[inline(never)]
        fn fake_com_setter(timeout: u32) {
            std::hint::black_box(timeout);
        }

        fn percentiles(samples: &mut [u128]) -> (u128, u128, u128) {
            samples.sort_unstable();
            let last = samples.len() - 1;
            (
                samples[last * 50 / 100],
                samples[last * 95 / 100],
                samples[last * 99 / 100],
            )
        }

        let cached = || {
            if timeout_needs_configuration(Some(2_500), 2_500) {
                fake_com_setter(2_500);
                fake_com_setter(2_500);
            }
        };
        let repeated = || {
            fake_com_setter(2_500);
            fake_com_setter(2_500);
        };
        for _ in 0..WARMUP {
            cached();
            repeated();
        }

        let mut cached_samples = Vec::with_capacity(SAMPLES);
        let mut repeated_samples = Vec::with_capacity(SAMPLES);
        for sample in 0..SAMPLES {
            let measure = |operation: &dyn Fn(), samples: &mut Vec<u128>| {
                let started = Instant::now();
                for _ in 0..CALLS_PER_SAMPLE {
                    operation();
                }
                samples.push(started.elapsed().as_nanos() / CALLS_PER_SAMPLE as u128);
            };
            if sample % 2 == 0 {
                measure(&cached, &mut cached_samples);
                measure(&repeated, &mut repeated_samples);
            } else {
                measure(&repeated, &mut repeated_samples);
                measure(&cached, &mut cached_samples);
            }
        }

        println!(
            "uia_timeout_probe samples={SAMPLES} calls_per_sample={CALLS_PER_SAMPLE} cached={:?} repeated={:?}",
            percentiles(&mut cached_samples),
            percentiles(&mut repeated_samples),
        );
    }

    #[test]
    #[ignore = "manual native pointer-target benchmark; run release with --test-threads=1"]
    fn pointer_target_resolution_performance_probe() {
        const WARMUP: usize = 2_000;
        const SAMPLES: usize = 20_000;

        fn percentiles(samples: &mut [u128]) -> (u128, u128, u128) {
            samples.sort_unstable();
            let last = samples.len() - 1;
            (
                samples[last * 50 / 100],
                samples[last * 95 / 100],
                samples[last * 99 / 100],
            )
        }

        for _ in 0..WARMUP {
            std::hint::black_box(window_under_pointer()).expect("native target resolution");
        }
        let mut samples = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let started = Instant::now();
            std::hint::black_box(window_under_pointer()).expect("native target resolution");
            samples.push(started.elapsed().as_nanos());
        }

        let allocation_region = Region::new(&INSTRUMENTED_SYSTEM);
        for _ in 0..SAMPLES {
            std::hint::black_box(window_under_pointer()).expect("native target resolution");
        }
        let allocations = allocation_region.change().allocations;
        println!(
            "windows_pointer_target_probe samples={SAMPLES} p50_p95_p99_ns={:?} allocations={allocations}",
            percentiles(&mut samples),
        );
        assert_eq!(
            allocations, 0,
            "the normal WindowFromPoint path must not allocate"
        );
    }

    #[test]
    fn native_provider_timeout_codes_are_retryable() {
        assert!(is_timeout_hresult(0x8013_1505_u32 as i32));
        assert!(is_timeout_hresult(0x8007_05B4_u32 as i32));
        assert!(is_timeout_hresult(0x8001_011F_u32 as i32));
        assert!(!is_timeout_hresult(0x8000_4005_u32 as i32));
    }

    #[test]
    fn higher_z_order_windows_hide_only_covered_target_centres() {
        let bounds = Rect::new(0.0, 0.0, 200.0, 100.0);
        let item = target(20.0, 20.0, "Save", SemanticRole::Button);
        let mut plan = test_scan_plan(UiScanRequest {
            screen_bounds: Vec::new(),

            scope: crate::api::UiScanScope::Window,
            id: 1,
            timeout_ms: 1_000,
            bounds: Some(bounds),
            roles: Vec::new(),
            max_depth: 8,
            visible_only: true,
            clickable_only: true,
            strategy: UiScanStrategy::AxTree,
            vision: VisionOptions::default(),
            app: None,
        });
        assert!(plan.target_center_is_visible(&item));
        let plan = Arc::get_mut(&mut plan).expect("test owns the only plan reference");
        plan.occluders = SmallVec::from_slice(&[Rect::new(30.0, 25.0, 20.0, 20.0)]);
        plan.windows[0].occluder_end = 1;
        assert!(!plan.target_center_is_visible(&item));
        plan.occluders = SmallVec::from_slice(&[Rect::new(0.0, 0.0, 20.0, 20.0)]);
        assert!(plan.target_center_is_visible(&item));
    }

    #[test]
    fn common_window_and_occluder_snapshot_stays_inline() {
        let mut windows = SmallVec::<[ScanWindow; MAX_SCAN_WINDOWS]>::new();
        let mut occluders = SmallVec::<[Rect; MAX_SCAN_WINDOWS]>::new();
        for index in 0..MAX_SCAN_WINDOWS {
            let bounds = Rect::new(index as f64, 0.0, 100.0, 100.0);
            windows.push(ScanWindow {
                hwnd: index as isize,
                bounds,
                occluder_end: index,
            });
            occluders.push(bounds);
        }
        assert!(!windows.spilled());
        assert!(!occluders.spilled());
    }

    #[test]
    #[ignore = "global allocation counter requires --test-threads=1; ordinary CI checks structural invariants"]
    fn shared_scan_plan_has_one_generation_allocation() {
        let request = UiScanRequest {
            screen_bounds: Vec::new(),

            scope: crate::api::UiScanScope::Window,
            id: 2,
            timeout_ms: 1_000,
            bounds: Some(Rect::new(0.0, 0.0, 1_920.0, 1_080.0)),
            roles: Vec::new(),
            max_depth: 8,
            visible_only: true,
            clickable_only: true,
            strategy: UiScanStrategy::Hybrid,
            vision: VisionOptions::default(),
            app: None,
        };
        let allocation_region = Region::new(&INSTRUMENTED_SYSTEM);
        let plan = test_scan_plan(request);
        let allocations = allocation_region.change().allocations;
        std::hint::black_box(&plan);
        assert_eq!(allocations, 1, "only Arc<WindowsScanPlan> should allocate");
    }

    #[test]
    fn shared_scan_plan_uses_one_arc_and_inline_common_snapshots() {
        let request = UiScanRequest {
            screen_bounds: Vec::new(),

            scope: crate::api::UiScanScope::Window,
            id: 2,
            timeout_ms: 1_000,
            bounds: Some(Rect::new(0.0, 0.0, 1_920.0, 1_080.0)),
            roles: Vec::new(),
            max_depth: 8,
            visible_only: true,
            clickable_only: true,
            strategy: UiScanStrategy::Hybrid,
            vision: VisionOptions::default(),
            app: None,
        };
        let plan = test_scan_plan(request);
        assert_eq!(Arc::strong_count(&plan), 1);
        assert!(!plan.windows.spilled());
        assert!(!plan.occluders.spilled());
        let shared = Arc::clone(&plan);
        assert_eq!(Arc::strong_count(&plan), 2);
        drop(shared);
        assert_eq!(Arc::strong_count(&plan), 1);
    }

    #[test]
    fn window_bounds_conversion_rejects_empty_rectangles() {
        assert_eq!(
            rect_from_native(RECT {
                left: -100,
                top: 20,
                right: 300,
                bottom: 220,
            }),
            Some(Rect::new(-100.0, 20.0, 400.0, 200.0))
        );
        assert!(rect_from_native(RECT::default()).is_none());
        assert_eq!(
            rect_from_native(RECT {
                left: i32::MIN,
                top: i32::MIN,
                right: i32::MAX,
                bottom: i32::MAX,
            }),
            Some(Rect::new(
                f64::from(i32::MIN),
                f64::from(i32::MIN),
                4_294_967_295.0,
                4_294_967_295.0,
            ))
        );
    }

    #[test]
    fn rejects_degenerate_and_container_targets() {
        let window = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let mut item = target(10.0, 10.0, "Save", SemanticRole::Button);
        assert!(is_usable(&item, window));
        item.rect.width = 1.0;
        assert!(!is_usable(&item, window));
        item.rect = window;
        assert!(!is_usable(&item, window));
        item.rect = Rect::new(f64::NAN, 10.0, 40.0, 20.0);
        assert!(!is_usable(&item, window));
    }

    #[test]
    #[ignore = "microbenchmark probe; run in release with --test-threads=1"]
    fn rect_filter_before_strings_performance_probe() {
        const WARMUP: usize = 2_000;
        const SAMPLES: usize = 20_000;
        const CALLS_PER_SAMPLE: usize = 100;

        fn percentiles(samples: &mut [u128]) -> (u128, u128, u128) {
            samples.sort_unstable();
            let last = samples.len() - 1;
            (
                samples[last * 50 / 100],
                samples[last * 95 / 100],
                samples[last * 99 / 100],
            )
        }

        let within = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let rejected = Rect::new(2000.0, 2000.0, 40.0, 20.0);
        let early = || std::hint::black_box(rect_is_usable(&rejected, within));
        let late = || {
            let target = to_target(rejected, "Save changes".to_owned(), 50_000);
            std::hint::black_box(is_usable(&target, within))
        };
        for _ in 0..WARMUP {
            early();
            late();
        }
        let mut early_samples = Vec::with_capacity(SAMPLES);
        let mut late_samples = Vec::with_capacity(SAMPLES);
        for sample in 0..SAMPLES {
            let measure = |operation: &dyn Fn() -> bool, samples: &mut Vec<u128>| {
                let started = Instant::now();
                for _ in 0..CALLS_PER_SAMPLE {
                    std::hint::black_box(operation());
                }
                samples.push(started.elapsed().as_nanos() / CALLS_PER_SAMPLE as u128);
            };
            if sample % 2 == 0 {
                measure(&early, &mut early_samples);
                measure(&late, &mut late_samples);
            } else {
                measure(&late, &mut late_samples);
                measure(&early, &mut early_samples);
            }
        }
        println!(
            "uia_rect_filter_probe samples={SAMPLES} calls_per_sample={CALLS_PER_SAMPLE} early={:?} late={:?}",
            percentiles(&mut early_samples),
            percentiles(&mut late_samples),
        );
    }
}
