//! Dedicated low-level keyboard hook with per-event disposition handshakes.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_UP, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_QUIT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use crate::api::backend::{BackendEvent, KeyDisposition};
use crate::api::command::{ButtonAction, MouseButton};
use crate::api::geometry::Point;
use crate::api::input::{InputEvent, Key, KeyState};
use crate::support::worker::WorkerJoin;

use super as input;
use super::super::native;
use crate::platform::common::disposition_mailbox::DispositionMailbox;

pub const TIMEOUT_WARNING: &str =
    "keyboard disposition timed out; using native key pairing fallback";

struct Envelope {
    event: BackendEvent,
    generation: Option<u64>,
}

struct EventSink {
    sender: SyncSender<Envelope>,
    mailbox: Arc<DispositionMailbox>,
}

/// Actual native decisions survive a slow engine turn. In particular, timeout
/// must not forward a repeat or release after Windows never saw the press.
#[derive(Clone, Copy, Default)]
struct NativeKeyDecisions {
    held: [u64; 4],
    consumed: [u64; 4],
}

impl NativeKeyDecisions {
    fn timeout_fallback(&self, virtual_key: u32) -> KeyDisposition {
        let word = virtual_key as usize / 64;
        let mask = 1u64 << (virtual_key as usize % 64);
        if word < self.held.len() && self.held[word] & self.consumed[word] & mask != 0 {
            KeyDisposition::Consume
        } else {
            KeyDisposition::Forward
        }
    }

    fn resolve(
        &mut self,
        virtual_key: u32,
        state: KeyState,
        proposed: Option<KeyDisposition>,
    ) -> KeyDisposition {
        let word = virtual_key as usize / 64;
        if word >= self.held.len() {
            return proposed.unwrap_or(KeyDisposition::Forward);
        }
        let mask = 1u64 << (virtual_key as usize % 64);
        let disposition = if self.held[word] & mask != 0 {
            if self.consumed[word] & mask != 0 {
                KeyDisposition::Consume
            } else {
                KeyDisposition::Forward
            }
        } else {
            proposed.unwrap_or(KeyDisposition::Forward)
        };
        match state {
            KeyState::Down => {
                self.held[word] |= mask;
                if disposition == KeyDisposition::Consume {
                    self.consumed[word] |= mask;
                } else {
                    self.consumed[word] &= !mask;
                }
            }
            KeyState::Up => {
                self.held[word] &= !mask;
                self.consumed[word] &= !mask;
            }
        }
        disposition
    }
}

thread_local! {
    static EVENT_SINK: RefCell<Option<EventSink>> = const { RefCell::new(None) };
}
static WAKE_THREAD: AtomicU32 = AtomicU32::new(0);
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
static WAKE_FAILED: AtomicBool = AtomicBool::new(false);
static TIMEOUT_WARNING_PENDING: AtomicBool = AtomicBool::new(false);
static POINTER_WAKE_ENABLED: AtomicBool = AtomicBool::new(false);
static POINTER_PENDING: AtomicU64 = AtomicU64::new(0);
static POINTER_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static CONSUMED_POINTER_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static LATEST_POINTER: AtomicU64 = AtomicU64::new(0);
const WAKE_MESSAGE: u32 = WM_APP + 0x4D;
const RESET_PRESSED_MESSAGE: u32 = WM_APP + 0x4F;
const INJECTION_MESSAGE: u32 = WM_APP + 0x50;
const MENU_MASK_MESSAGE: u32 = WM_APP + 0x51;
const RENEW_HOOK_MESSAGE: u32 = WM_APP + 0x52;
const HOOK_RENEW_INTERVAL_MS: u32 = 30_000;
const HOOK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const TEST_RETIRE_HOOKS_MESSAGE: u32 = WM_APP + 0x53;
#[cfg(test)]
static TEST_RENEWALS: AtomicU32 = AtomicU32::new(0);
#[cfg(test)]
static TEST_HOOKS_RETIRED: AtomicBool = AtomicBool::new(false);

/// Native input work executed only from the hook thread's message loop. A
/// posted request cannot run until the physical-key callback ahead of it has
/// returned, closing the barrier-to-SendInput race on the engine thread.
pub(in crate::platform::windows) enum InjectionRequest {
    MouseButton {
        button: MouseButton,
        action: ButtonAction,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    Key {
        key: Key,
        state: KeyState,
    },
    Keys(Vec<(Key, KeyState)>),
    Chord(input::KeyChordBatch),
    MappedChord {
        chord: input::KeyChordBatch,
        modifiers: input::KeyChordBatch,
    },
}

impl InjectionRequest {
    fn execute(self) -> Result<(), String> {
        match self {
            Self::MappedChord { chord, modifiers } => {
                input::send_chord_suspending(&chord, &modifiers, PRESSED.with(Cell::get))
            }
            Self::MouseButton { button, action } => match input::mouse_button(button, action) {
                Ok(()) => Ok(()),
                Err(error) if matches!(action, ButtonAction::Click | ButtonAction::DoubleClick) => {
                    match input::mouse_button(button, ButtonAction::Release) {
                        Ok(()) => Err(format!(
                            "request=mouse button={button:?} action={action:?}; {error}; a defensive {button:?} release completed"
                        )),
                        Err(release_error) => Err(format!(
                            "request=mouse button={button:?} action={action:?}; {error}; defensive {button:?} release also failed: {release_error}"
                        )),
                    }
                }
                Err(error) if action == ButtonAction::Release => {
                    match input::mouse_button(button, ButtonAction::Release) {
                        Ok(()) => Err(format!(
                            "request=mouse button={button:?} action={action:?}; {error}; a defensive {button:?} release completed"
                        )),
                        Err(release_error) => Err(format!(
                            "request=mouse button={button:?} action={action:?}; {error}; defensive {button:?} release also failed: {release_error}"
                        )),
                    }
                }
                Err(error) => Err(format!(
                    "request=mouse button={button:?} action={action:?}; {error}"
                )),
            },
            Self::Scroll { dx, dy } => input::scroll(dx, dy)
                .map_err(|error| format!("request=scroll dx={dx:.3} dy={dy:.3}; {error}")),
            Self::Key { key, state } => match input::send_key(&key, state) {
                Ok(()) => Ok(()),
                Err(error) if state == KeyState::Up => match input::send_key(&key, KeyState::Up) {
                    Ok(()) => Err(format!(
                        "request=key key={key} state={state:?}; {error}; a defensive key release completed"
                    )),
                    Err(release_error) => Err(format!(
                        "request=key key={key} state={state:?}; {error}; defensive key release also failed: {release_error}"
                    )),
                },
                Err(error) => Err(format!("request=key key={key} state={state:?}; {error}")),
            },
            Self::Keys(events) => {
                let event_count = events.len();
                match input::send_keys(&events) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        // A partially accepted chord may have left one of its
                        // synthetic Down edges active. Releasing every key
                        // that had a Down edge is safe even when Windows
                        // accepted none of them, and keeps late asynchronous
                        // failures from leaving a modifier latched.
                        let mut release_failures = crate::support::errors::ErrorBundle::default();
                        for (key, state) in events.iter().rev() {
                            if *state != KeyState::Down {
                                continue;
                            }
                            if let Err(cleanup_error) = input::send_key(key, KeyState::Up) {
                                release_failures
                                    .push(format!("release synthetic {key}"), cleanup_error);
                            }
                        }
                        match release_failures.into_result() {
                            Err(cleanup_error) => Err(format!(
                                "request=keyboard_chord events={event_count}; {error}; defensive key release also failed: {cleanup_error}"
                            )),
                            Ok(()) => Err(format!(
                                "request=keyboard_chord events={event_count}; {error}; defensive key releases completed"
                            )),
                        }
                    }
                }
            }
            Self::Chord(chord) => input::send_chord(&chord)
                .map_err(|error| format!("request=keyboard_chord; {error}")),
        }
    }
}

struct PendingInjection {
    generation: u32,
    request: InjectionRequest,
}

#[derive(Debug)]
enum InjectionSubmissionFailure {
    Full,
    Post(String),
}

impl InjectionSubmissionFailure {
    fn stage(&self) -> &'static str {
        match self {
            Self::Full => "reserve",
            Self::Post(_) => "post",
        }
    }
}

const MAX_PENDING_INJECTIONS: usize = 32;

struct InjectionQueueState {
    pending: VecDeque<PendingInjection>,
    wake_posted: bool,
}

impl Default for InjectionQueueState {
    fn default() -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_PENDING_INJECTIONS),
            wake_posted: false,
        }
    }
}

/// A small bounded queue breaks the hook/engine lock cycle without adding a
/// worker thread. Submission never waits for the hook: the hook drains the
/// queue after any physical callbacks that were already in its message queue.
/// Successful requests are silent; only an execution failure returns to the
/// engine as a backend event.
#[derive(Default)]
struct InjectionQueue {
    next_generation: AtomicU32,
    state: Mutex<InjectionQueueState>,
}

impl InjectionQueue {
    fn submit(
        &self,
        request: InjectionRequest,
        post_wake: impl FnOnce(u32) -> Result<(), String>,
    ) -> Result<u32, (u32, InjectionSubmissionFailure)> {
        let generation = self
            .next_generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.pending.len() >= MAX_PENDING_INJECTIONS {
            return Err((generation, InjectionSubmissionFailure::Full));
        }
        let needs_wake = !state.wake_posted;
        state.pending.push_back(PendingInjection {
            generation,
            request,
        });
        if needs_wake {
            if let Err(error) = post_wake(generation) {
                let removed = state.pending.pop_back();
                debug_assert!(removed.is_some_and(|pending| pending.generation == generation));
                return Err((generation, InjectionSubmissionFailure::Post(error)));
            }
            state.wake_posted = true;
        }
        Ok(generation)
    }

    fn take_next(&self) -> Option<PendingInjection> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let next = state.pending.pop_front();
        if next.is_none() {
            state.wake_posted = false;
        }
        next
    }

    fn abandon_pending(&self) -> usize {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let count = state.pending.len();
        state.pending.clear();
        state.wake_posted = false;
        count
    }
}

const VK_LMENU_VALUE: u16 = 0xA4;
const VK_RMENU_VALUE: u16 = 0xA5;

/// Which physical Alt keys have already been forwarded to Windows. Keeping
/// this as two bits avoids allocation and lets physical Alt remain visible to
/// the foreground application, mouse shortcuts, AHK and Quicker.
#[derive(Clone, Copy, Default)]
struct ForwardedAlt(u8);

impl ForwardedAlt {
    fn observe(
        &mut self,
        virtual_key: u16,
        state: KeyState,
        repeat: bool,
        is_modifier: bool,
        disposition: KeyDisposition,
    ) -> bool {
        let disposition = match disposition {
            KeyDisposition::Defer => KeyDisposition::Forward,
            other => other,
        };
        let alt_mask = match virtual_key {
            VK_LMENU_VALUE => 1,
            VK_RMENU_VALUE => 2,
            _ => 0,
        };
        if alt_mask != 0 {
            match (state, disposition) {
                (KeyState::Down, KeyDisposition::Forward) => self.0 |= alt_mask,
                (KeyState::Up, _) => self.0 &= !alt_mask,
                _ => {}
            }
            return false;
        }

        state == KeyState::Down
            && (!repeat || input::CHARACTER_CAPTURE.captures_text())
            && !is_modifier
            && disposition == KeyDisposition::Consume
            && self.0 != 0
    }
}

thread_local! {
    /// Virtual keys are one byte. A fixed bitset avoids allocating a tree node
    /// for every held key inside the latency-sensitive hook callback.
    static PRESSED: Cell<[u64; 4]> = const { Cell::new([0; 4]) };
    static NATIVE_DECISIONS: Cell<NativeKeyDecisions> = const { Cell::new(NativeKeyDecisions {
        held: [0; 4], consumed: [0; 4],
    }) };
    /// Physical Alt state that has already reached the rest of Windows.
    static FORWARDED_ALT: Cell<ForwardedAlt> = const { Cell::new(ForwardedAlt(0)) };
}

pub struct HookThread {
    receiver: Receiver<Envelope>,
    mailbox: Arc<DispositionMailbox>,
    injection: Arc<InjectionQueue>,
    pending: Option<u64>,
    thread_id: u32,
    worker: Option<WorkerJoin>,
    retry_after: Option<Instant>,
}

struct OwnedHook {
    raw: HHOOK,
    _thread: PhantomData<Rc<()>>,
}

impl OwnedHook {
    fn new(raw: HHOOK) -> Self {
        Self {
            raw,
            _thread: PhantomData,
        }
    }

    /// Return whether capture continuity cannot be trusted. Routine replacement
    /// of a live hook preserves holds; a silently removed hook may have missed
    /// any key/button release and requires the complete input reset.
    fn retire(&mut self) -> bool {
        if self.raw.is_invalid() {
            return false;
        }
        let raw = std::mem::take(&mut self.raw);
        // SAFETY: the handle came from a successful SetWindowsHookExW call,
        // this non-Send guard remains on the installing thread. Taking the
        // handle ensures both explicit retirement and Drop unhook only once.
        if let Err(error) = unsafe { UnhookWindowsHookEx(raw) } {
            // Windows can silently retire a timed-out low-level hook. Its
            // already-invalid handle is an expected cleanup result on renewal.
            if error.code()
                != windows::core::HRESULT::from_win32(
                    windows::Win32::Foundation::ERROR_INVALID_HOOK_HANDLE.0,
                )
            {
                crate::report_error!("windows-hook", "cannot remove hook: {error}");
            }
            return true;
        }
        false
    }
}

impl Drop for OwnedHook {
    fn drop(&mut self) {
        self.retire();
    }
}

impl HookThread {
    pub fn start() -> Result<Self, String> {
        // Build canonical shared Key values before the first physical key edge
        // reaches the latency-sensitive hook callback.
        input::prewarm_key_map();
        input::CHARACTER_CAPTURE.configure(&[]);
        // A backend can be recreated in the same process by tests or recovery.
        // Physical pointer movement stays silent until an overlay is presented.
        set_pointer_wake_enabled(false);
        TIMEOUT_WARNING_PENDING.store(false, Ordering::Release);
        WAKE_FAILED.store(false, Ordering::Release);
        // Ensure the engine thread has a message queue before hook callbacks
        // try to wake it with PostThreadMessageW.
        let owner_thread = native::prepare_thread_message_queue();
        // The hook is synchronous, so at most a small bounded burst can be
        // outstanding. Preallocate the queue instead of growing an unbounded
        // linked channel on physical key edges.
        let (event_tx, event_rx) = mpsc::sync_channel(32);
        let mailbox = Arc::new(DispositionMailbox::default());
        let injection = Arc::new(InjectionQueue::default());
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_mailbox = Arc::clone(&mailbox);
        let thread_injection = Arc::clone(&injection);
        let mut worker = WorkerJoin::spawn(
            "Windows input hook",
            std::thread::Builder::new().name("keysteer-keyboard-hook".into()),
            move || {
                hook_thread(
                    event_tx,
                    thread_mailbox,
                    thread_injection,
                    ready_tx,
                    owner_thread,
                )
            },
        )?;
        let thread_id = match worker.wait_ready(&ready_rx, HOOK_STOP_TIMEOUT) {
            Ok(Ok(thread_id)) => thread_id,
            Ok(Err(error)) => {
                if let Err(cleanup) = worker.join_timeout(HOOK_STOP_TIMEOUT) {
                    crate::report_error!(
                        "windows-hook",
                        "input-hook startup cleanup failed: {cleanup}"
                    );
                }
                return Err(error);
            }
            Err(error) => {
                if let Err(cleanup) = worker.join_timeout(HOOK_STOP_TIMEOUT) {
                    crate::report_error!(
                        "windows-hook",
                        "input-hook startup cleanup failed: {cleanup}"
                    );
                }
                return Err(error);
            }
        };
        Ok(Self {
            receiver: event_rx,
            mailbox,
            injection,
            pending: None,
            thread_id,
            worker: Some(worker),
            retry_after: None,
        })
    }

    pub fn next_event(&mut self) -> Option<BackendEvent> {
        if take_wake_failure() {
            return Some(BackendEvent::Warning(
                "PostThreadMessageW could not wake the engine for hooked input".into(),
            ));
        }
        let received = self.receiver.try_recv();
        if matches!(received, Err(mpsc::TryRecvError::Disconnected)) {
            return self.recover_stopped_thread();
        }
        if let Ok(envelope) = received {
            if matches!(
                &envelope.event,
                BackendEvent::Warning(message) if message == TIMEOUT_WARNING
            ) {
                TIMEOUT_WARNING_PENDING.store(false, Ordering::Release);
            }
            self.pending = envelope.generation;
            return Some(envelope.event);
        }
        take_latest_pointer().map(BackendEvent::PointerMoved)
    }

    #[cold]
    fn recover_stopped_thread(&mut self) -> Option<BackendEvent> {
        let now = Instant::now();
        if self.retry_after.is_some_and(|deadline| now < deadline) {
            return None;
        }
        self.retry_after = Some(now + Duration::from_secs(30));
        // Never replace an owner until its previous native thread has joined.
        match self.stop().and_then(|()| Self::start()) {
            Ok(replacement) => {
                *self = replacement;
                Some(BackendEvent::InputStateReset)
            }
            Err(error) => Some(BackendEvent::InputCaptureLost(format!(
                "Windows input hook stopped; restart failed: {error}; retrying in 30 seconds"
            ))),
        }
    }

    pub fn set_disposition(&mut self, disposition: KeyDisposition) -> Result<(), String> {
        let generation = self
            .pending
            .take()
            .ok_or_else(|| "no keyboard event is awaiting a disposition".to_string())?;
        if self.mailbox.complete(generation, disposition) {
            Ok(())
        } else {
            Err("keyboard disposition deadline expired".into())
        }
    }

    /// Queue SendInput work without waiting on the hook thread. A synchronous
    /// wait here can deadlock when the next physical callback is already
    /// waiting for the engine's disposition. Execution failures return later
    /// as `BackendEvent::InputInjectionFailed`; successful requests stay
    /// allocation- and log-free after this bounded enqueue.
    pub fn inject(&self, request: InjectionRequest) -> Result<(), String> {
        if self.thread_id == 0 {
            return Err("keyboard hook stopped before synthetic input could be submitted".into());
        }
        self.injection
            .submit(request, |generation| {
                native::post_thread_message(
                    self.thread_id,
                    INJECTION_MESSAGE,
                    generation as usize,
                )
                .map_err(|error| error.to_string())
            })
            .map(|_| ())
            .map_err(|(generation, failure)| {
                let stage = failure.stage();
                let error = match failure {
                    InjectionSubmissionFailure::Full => {
                        format!("native input queue reached its {MAX_PENDING_INJECTIONS}-request bound")
                    }
                    InjectionSubmissionFailure::Post(error) => {
                        format!("cannot wake the input hook for native input: {error}")
                    }
                };
                format!(
                    "{error}; injection={{route=hook_queue, stage={stage}, generation={generation}, native_thread={}, version={}}}",
                    self.thread_id,
                    env!("CARGO_PKG_VERSION")
                )
            })
    }

    pub fn stop(&mut self) -> Result<(), String> {
        let now = Instant::now();
        let deadline = now.checked_add(HOOK_STOP_TIMEOUT).unwrap_or(now);
        self.stop_until(deadline)
    }

    /// Stop waiting for Engine decisions before joining unrelated workers.
    /// Keep the native hook alive to execute queued input releases.
    pub(in crate::platform::windows) fn close_dispositions(&mut self) {
        self.mailbox.close();
        self.pending = None;
    }

    pub fn stop_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.close_dispositions();
        if self.worker.is_none() {
            return Ok(());
        }
        let mut post_failure = None;
        if self.thread_id != 0
            && let Err(error) = native::post_thread_message(self.thread_id, WM_QUIT, 0)
        {
            post_failure = Some(format!("cannot request input hook shutdown: {error}"));
        }
        let result = self
            .worker
            .as_mut()
            .map_or(Ok(()), |worker| worker.join_until(deadline));
        if result.is_ok() {
            self.worker.take();
            self.thread_id = 0;
        }
        match (result, post_failure) {
            // ERROR_INVALID_THREAD_ID commonly means the worker completed
            // between the shutdown check and PostThreadMessage. A successful
            // join proves that no native resource remains.
            (Ok(()), _) => Ok(()),
            (Err(join), Some(post)) => Err(format!("{post}; cleanup: {join}")),
            (Err(join), None) => Err(join),
        }
    }
}

impl Drop for HookThread {
    fn drop(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(WorkerJoin::shutdown_failure_was_returned)
        {
            return;
        }
        if let Err(error) = self.stop() {
            crate::support::logging::report_error("windows-hook", &error);
        }
    }
}

fn install_hooks() -> Result<(OwnedHook, OwnedHook), String> {
    // SAFETY: the callback has the required ABI, is process-lifetime code, and
    // the resulting handle is immediately placed in its thread-bound guard.
    let keyboard_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0) }
        .map(OwnedHook::new)
        .map_err(|error| format!("SetWindowsHookExW failed: {error}"))?;
    // SAFETY: the callback has the required ABI, is process-lifetime code, and
    // the resulting handle is immediately placed in its thread-bound guard.
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) }
        .map(OwnedHook::new)
        .map_err(|error| format!("SetWindowsHookExW(mouse) failed: {error}"))?;
    Ok((keyboard_hook, mouse_hook))
}

/// Run between callbacks on their installing thread; never inject a probe key.
pub(in crate::platform::windows) fn request_renewal(capture_lost: bool) -> Result<(), String> {
    let thread = HOOK_THREAD.load(Ordering::Acquire);
    if thread == 0 {
        // A stopped worker is recovered through its disconnected event queue.
        return Ok(());
    }
    native::post_thread_message(thread, RENEW_HOOK_MESSAGE, usize::from(capture_lost))
        .map_err(|error| format!("cannot request Windows hook renewal: {error}"))
}

fn hook_thread(
    sender: SyncSender<Envelope>,
    mailbox: Arc<DispositionMailbox>,
    injection: Arc<InjectionQueue>,
    ready: SyncSender<Result<u32, String>>,
    wake_thread: u32,
) {
    let mut hooks = match install_hooks() {
        Ok(hooks) => Some(hooks),
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let thread_id = native::prepare_thread_message_queue();
    #[cfg(test)]
    {
        TEST_RENEWALS.store(0, Ordering::Release);
        TEST_HOOKS_RETIRED.store(false, Ordering::Release);
    }
    let renewal_timer = match native::ThreadTimer::new(HOOK_RENEW_INTERVAL_MS) {
        Ok(timer) => timer,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    HOOK_THREAD.store(thread_id, Ordering::Release);
    EVENT_SINK.with(|current| *current.borrow_mut() = Some(EventSink { sender, mailbox }));
    WAKE_THREAD.store(wake_thread, Ordering::Release);
    POINTER_PENDING.store(0, Ordering::Release);
    if ready.send(Ok(thread_id)).is_err() {
        EVENT_SINK.with(|current| current.borrow_mut().take());
        WAKE_THREAD.store(0, Ordering::Release);
        HOOK_THREAD.store(0, Ordering::Release);
        return;
    }
    crate::support::perf_probe::mark("hook_ready");

    let mut message = MSG::default();
    loop {
        let status = native::get_window_message(&mut message);
        if status == 0 {
            break;
        }
        if status == -1 {
            WAKE_FAILED.store(true, Ordering::Release);
            break;
        }
        #[cfg(test)]
        if message.message == TEST_RETIRE_HOOKS_MESSAGE {
            hooks.take();
            TEST_HOOKS_RETIRED.store(true, Ordering::Release);
            continue;
        }
        if renewal_timer.matches(&message) || message.message == RENEW_HOOK_MESSAGE {
            // Install the replacement first: a failed attempt cannot discard
            // working hooks. Routine renewal preserves active keys and modes.
            let mut reset_input = message.message == RENEW_HOOK_MESSAGE && message.wParam.0 != 0;
            match install_hooks() {
                Ok(replacement) => {
                    if let Some((mut keyboard, mut mouse)) = hooks.replace(replacement) {
                        // Always retire both, even when the first reports loss.
                        let keyboard_lost = keyboard.retire();
                        let mouse_lost = mouse.retire();
                        reset_input |= keyboard_lost || mouse_lost;
                    } else {
                        reset_input = true;
                    }
                    #[cfg(test)]
                    TEST_RENEWALS.fetch_add(1, Ordering::Release);
                }
                Err(error) => {
                    crate::report_error!("windows-hook", "cannot renew input hooks: {error}")
                }
            }
            if reset_input {
                // Old queued Downs must not execute after the engine releases
                // the previous session. Cleanup reissues releases for every
                // synthetic hold still owned by the engine.
                injection.abandon_pending();
                PRESSED.with(|pressed| pressed.set([0; 4]));
                NATIVE_DECISIONS.with(|decisions| decisions.set(NativeKeyDecisions::default()));
                FORWARDED_ALT.with(|alt| alt.set(ForwardedAlt::default()));
                if !send_envelope(Envelope {
                    event: BackendEvent::InputStateReset,
                    generation: None,
                }) {
                    crate::report_error!(
                        "windows-hook",
                        "cannot publish input reset after session recovery"
                    );
                    // Never capture fresh input with only the native half
                    // reset. Disconnecting invokes the existing owner-thread
                    // recovery, which publishes reset after draining old input.
                    break;
                }
            }
            continue;
        }
        if message.message == RESET_PRESSED_MESSAGE {
            PRESSED.with(|pressed| pressed.set([0; 4]));
            NATIVE_DECISIONS.with(|decisions| decisions.set(NativeKeyDecisions::default()));
            FORWARDED_ALT.with(|alt| alt.set(ForwardedAlt::default()));
            continue;
        }
        if message.message == INJECTION_MESSAGE {
            while let Some(pending) = injection.take_next() {
                if let Err(error) = pending.request.execute() {
                    let message = format!(
                        "{error}; injection={{route=hook_queue, stage=execute, generation={}, native_thread={thread_id}, version={}}}",
                        pending.generation,
                        env!("CARGO_PKG_VERSION")
                    );
                    if !send_envelope(Envelope {
                        event: BackendEvent::InputInjectionFailed(message.clone()),
                        generation: None,
                    }) {
                        crate::support::logging::report_error("windows-input", message);
                    }
                }
            }
            continue;
        }
        if message.message == MENU_MASK_MESSAGE {
            if let Err(error) = input::send_menu_mask() {
                let _ = send_envelope(Envelope {
                    event: BackendEvent::Warning(format!(
                        "could not mask the Windows Alt menu after a consumed shortcut: {error}"
                    )),
                    generation: None,
                });
            }
            continue;
        }
        // SAFETY: `message` was initialized by GetMessageW and is dispatched
        // synchronously on the same owning thread.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    drop(renewal_timer);
    drop(hooks);
    let abandoned = injection.abandon_pending();
    if abandoned != 0 {
        let _ = send_envelope(Envelope {
            event: BackendEvent::InputInjectionFailed(format!(
                "input hook stopped with {abandoned} native input request(s) still queued; injection={{route=hook_queue, stage=shutdown, native_thread={thread_id}, version={}}}",
                env!("CARGO_PKG_VERSION")
            )),
            generation: None,
        });
    }
    EVENT_SINK.with(|current| current.borrow_mut().take());
    WAKE_THREAD.store(0, Ordering::Release);
    HOOK_THREAD.store(0, Ordering::Release);
    set_pointer_wake_enabled(false);
}

fn send_envelope(envelope: Envelope) -> bool {
    let delivered = EVENT_SINK.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|sink| try_deliver(&sink.sender, envelope))
    });
    if !delivered {
        return false;
    }
    wake_owner();
    true
}

fn begin_disposition(event: BackendEvent) -> Option<(Arc<DispositionMailbox>, u64)> {
    let result = EVENT_SINK.with(|current| {
        let sink = current.borrow();
        let sink = sink.as_ref()?;
        let generation = sink.mailbox.try_begin()?;
        if !try_deliver(
            &sink.sender,
            Envelope {
                event,
                generation: Some(generation),
            },
        ) {
            // A lost Up can stale any key/button. Recover both the native
            // ledger and the engine on the existing hook-thread message path.
            let _ = request_renewal(true);
            return None;
        }
        Some((Arc::clone(&sink.mailbox), generation))
    })?;
    wake_owner();
    Some(result)
}

#[inline(always)]
fn try_deliver(sender: &SyncSender<Envelope>, envelope: Envelope) -> bool {
    sender.try_send(envelope).is_ok()
}

fn queue_timeout_warning() {
    if TIMEOUT_WARNING_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if let Err(error) = request_renewal(false) {
        // The low-frequency timer remains a fallback if this wake fails.
        let _ = send_envelope(Envelope {
            event: BackendEvent::Warning(error),
            generation: None,
        });
    }
    if !send_envelope(Envelope {
        event: BackendEvent::Warning(TIMEOUT_WARNING.into()),
        generation: None,
    }) {
        TIMEOUT_WARNING_PENDING.store(false, Ordering::Release);
    }
}

fn wake_owner() {
    let wake_thread = WAKE_THREAD.load(Ordering::Acquire);
    if wake_thread == 0 {
        return;
    }
    if native::post_thread_message(wake_thread, WAKE_MESSAGE, 0).is_err() {
        WAKE_FAILED.store(true, Ordering::Release);
    }
}

fn store_latest_pointer(point: Point) {
    let x = point.x as i32 as u32 as u64;
    let y = point.y as i32 as u32 as u64;
    // Release fences order the odd marker before the payload and the payload
    // before the final even marker. Readers only accept a value bracketed by
    // the same even sequence number.
    // Windows invokes this low-level mouse hook serially on its owner thread.
    // Ordinary stores preserve the seqlock protocol without locked RMW
    // instructions on every physical mouse edge.
    let odd = POINTER_SEQUENCE.load(Ordering::Relaxed).wrapping_add(1) | 1;
    POINTER_SEQUENCE.store(odd, Ordering::Relaxed);
    fence(Ordering::Release);
    LATEST_POINTER.store(x | (y << 32), Ordering::Relaxed);
    fence(Ordering::Release);
    POINTER_SEQUENCE.store(odd.wrapping_add(1), Ordering::Relaxed);
    if POINTER_WAKE_ENABLED.load(Ordering::Relaxed) && mark_pointer_pending() {
        wake_owner();
    }
}

pub(in crate::platform::windows) fn set_pointer_wake_enabled(enabled: bool) {
    POINTER_WAKE_ENABLED.store(enabled, Ordering::Release);
    if !enabled {
        POINTER_PENDING.store(0, Ordering::Release);
    }
}

#[inline]
fn take_wake_failure() -> bool {
    // The flag is false throughout normal operation. Avoid an unconditional
    // locked exchange on every backend poll while preserving the exchange for
    // the rare failure path.
    WAKE_FAILED.load(Ordering::Acquire) && WAKE_FAILED.swap(false, Ordering::AcqRel)
}

#[cfg(test)]
pub(in crate::platform::windows) fn pointer_wake_enabled() -> bool {
    POINTER_WAKE_ENABLED.load(Ordering::Acquire)
}

fn mark_pointer_pending() -> bool {
    // A counter, rather than a bool, closes the clear-vs-publish race: the
    // consumer's acquire swap either observes this release increment or a
    // concurrent producer observes zero and posts a fresh wake-up.
    POINTER_PENDING.fetch_add(1, Ordering::Release) == 0
}

fn take_latest_pointer() -> Option<Point> {
    // Empty polls dominate outside pointer bursts. A producer that races this
    // zero load increments from zero and posts its own wake, so returning now
    // cannot strand the new value.
    if POINTER_PENDING.load(Ordering::Acquire) == 0
        || POINTER_PENDING.swap(0, Ordering::Acquire) == 0
    {
        return None;
    }
    let (sequence, packed) = loop {
        let before = POINTER_SEQUENCE.load(Ordering::Acquire);
        if before & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let packed = LATEST_POINTER.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let after = POINTER_SEQUENCE.load(Ordering::Relaxed);
        if before == after {
            break (after, packed);
        }
    };
    if CONSUMED_POINTER_SEQUENCE.load(Ordering::Relaxed) == sequence {
        return None;
    }
    // `take_latest_pointer` has one engine-thread consumer, so this need not be
    // a locked read-modify-write operation.
    CONSUMED_POINTER_SEQUENCE.store(sequence, Ordering::Relaxed);
    Some(Point::new(
        (packed as u32 as i32) as f64,
        ((packed >> 32) as u32 as i32) as f64,
    ))
}

fn is_our_input(extra_info: usize) -> bool {
    extra_info == input::INJECTED_TAG
}

fn update_pressed_state(virtual_key: u32, state: KeyState) -> bool {
    PRESSED.with(|pressed| {
        let mut bits = pressed.get();
        let word = virtual_key as usize / 64;
        if word >= bits.len() {
            return false;
        }
        let mask = 1u64 << (virtual_key as usize % 64);
        match state {
            KeyState::Down => {
                let repeat = bits[word] & mask != 0;
                bits[word] |= mask;
                pressed.set(bits);
                repeat
            }
            KeyState::Up => {
                bits[word] &= !mask;
                pressed.set(bits);
                false
            }
        }
    })
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return native::call_next_hook(code, wparam, lparam);
    }

    // SAFETY: for a non-negative low-level keyboard callback Windows supplies
    // `lparam` as a valid KBDLLHOOKSTRUCT for this call's duration.
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    // Ignore only events tagged by this process. Keyboard remappers,
    // accessibility tools and software keyboards also set the Windows
    // injected flag; those inputs are user-owned and must remain bindable.
    if is_our_input(info.dwExtraInfo) {
        return native::call_next_hook(code, wparam, lparam);
    }

    let Some(key) = input::key_for_virtual_key(info.vkCode) else {
        return native::call_next_hook(code, wparam, lparam);
    };
    let is_modifier = key.is_modifier();
    let state = if info.flags.0 & LLKHF_UP.0 != 0 {
        KeyState::Up
    } else {
        KeyState::Down
    };
    let correlation_id = crate::support::perf_probe::next_correlation_id();
    crate::support::perf_probe::mark_correlated_value(
        "hook_received",
        correlation_id,
        info.vkCode as isize,
    );
    let repeat = update_pressed_state(info.vkCode, state);
    let event = BackendEvent::Input(InputEvent {
        character: if state == KeyState::Down
            && (!repeat || input::CHARACTER_CAPTURE.captures_text())
            && !is_modifier
            && input::CHARACTER_CAPTURE.is_enabled()
        {
            PRESSED.with(|pressed| {
                input::CHARACTER_CAPTURE.observe_candidate(
                    info.vkCode,
                    info.scanCode,
                    pressed.get(),
                )
            })
        } else {
            None
        },
        key,
        state,
        repeat,
        injected: false,
        timestamp_millis: info.time as u64,
    });
    let disposition = if let Some((mailbox, generation)) = begin_disposition(event) {
        let fallback =
            NATIVE_DECISIONS.with(|decisions| decisions.get().timeout_fallback(info.vkCode));
        match mailbox.wait_with_fallback(generation, Duration::from_millis(100), fallback) {
            Some(disposition) => Some(disposition),
            None => {
                queue_timeout_warning();
                None
            }
        }
    } else {
        None
    };
    let disposition = NATIVE_DECISIONS.with(|decisions| {
        let mut current = decisions.get();
        let disposition = current.resolve(info.vkCode, state, disposition);
        decisions.set(current);
        disposition
    });
    crate::support::perf_probe::mark_correlated("disposition_returned", correlation_id);
    mask_alt_menu(info.vkCode as u16, state, repeat, is_modifier, disposition);
    match disposition {
        KeyDisposition::Consume => return LRESULT(1),
        KeyDisposition::Defer | KeyDisposition::Forward => {}
    }
    native::call_next_hook(code, wparam, lparam)
}

fn mask_alt_menu(
    virtual_key: u16,
    state: KeyState,
    repeat: bool,
    is_modifier: bool,
    disposition: KeyDisposition,
) {
    let mask_menu = FORWARDED_ALT.with(|alt| {
        let mut alt_state = alt.get();
        let mask = alt_state.observe(virtual_key, state, repeat, is_modifier, disposition);
        alt.set(alt_state);
        mask
    });
    if mask_menu
        && let Err(error) =
            native::post_thread_wake(HOOK_THREAD.load(Ordering::Acquire), MENU_MASK_MESSAGE)
    {
        let _ = send_envelope(Envelope {
            event: BackendEvent::Warning(format!(
                "could not queue the Windows Alt menu mask after a consumed shortcut: {error}"
            )),
            generation: None,
        });
    }
}

fn mouse_button_input(message: u32, data: u32, timestamp: u32) -> Option<(u32, InputEvent)> {
    let state = match message {
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => KeyState::Down,
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => KeyState::Up,
        _ => return None,
    };
    // Use VK_LBUTTON/RBUTTON/MBUTTON/XBUTTON1/2, separate from keyboard slots.
    let (number, slot) = match message {
        WM_LBUTTONDOWN | WM_LBUTTONUP => (0, 1),
        WM_RBUTTONDOWN | WM_RBUTTONUP => (1, 2),
        WM_MBUTTONDOWN | WM_MBUTTONUP => (2, 4),
        WM_XBUTTONDOWN | WM_XBUTTONUP => match data >> 16 {
            1 => (3, 5),
            2 => (4, 6),
            _ => return None,
        },
        _ => return None,
    };
    let key = Key::mouse_button(number)?;
    Some((
        slot,
        InputEvent {
            character: None,
            key,
            state,
            repeat: false,
            injected: false,
            timestamp_millis: u64::from(timestamp),
        },
    ))
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let message = wparam.0 as u32;
    if code >= 0
        && matches!(
            message,
            WM_MOUSEMOVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_MBUTTONDOWN
                | WM_MBUTTONUP
                | WM_XBUTTONDOWN
                | WM_XBUTTONUP
        )
    {
        // SAFETY: for a non-negative low-level mouse callback Windows supplies
        // `lparam` as a valid MSLLHOOKSTRUCT for this call's duration.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if message == WM_MOUSEMOVE {
            store_latest_pointer(Point::new(info.pt.x as f64, info.pt.y as f64));
        } else if !is_our_input(info.dwExtraInfo)
            && let Some((native_key, mut input)) =
                mouse_button_input(message, info.mouseData, info.time)
        {
            let state = input.state;
            input.repeat = update_pressed_state(native_key, state);
            let repeat = input.repeat;
            let proposed =
                begin_disposition(BackendEvent::Input(input)).and_then(|(mailbox, generation)| {
                    let fallback = NATIVE_DECISIONS
                        .with(|decisions| decisions.get().timeout_fallback(native_key));
                    let result = mailbox.wait_with_fallback(
                        generation,
                        Duration::from_millis(100),
                        fallback,
                    );
                    if result.is_none() {
                        queue_timeout_warning();
                    }
                    result
                });
            let disposition = NATIVE_DECISIONS.with(|decisions| {
                let mut current = decisions.get();
                let disposition = current.resolve(native_key, state, proposed);
                decisions.set(current);
                disposition
            });
            mask_alt_menu(native_key as u16, state, repeat, false, disposition);
            if disposition == KeyDisposition::Consume {
                return LRESULT(1);
            }
        }
    }
    native::call_next_hook(code, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    fn timeout_acknowledgement_follows_native_keyboard_and_mouse_button_pairing() {
        for key in [1, 2, 4, 5, 6, 65, 160, 255, 256] {
            for pressed in [
                None,
                Some(KeyDisposition::Forward),
                Some(KeyDisposition::Consume),
            ] {
                for state in [KeyState::Down, KeyState::Up] {
                    let mut native = NativeKeyDecisions::default();
                    if let Some(decision) = pressed {
                        native.resolve(key, KeyState::Down, Some(decision));
                    }
                    let fallback = native.timeout_fallback(key);
                    let mailbox = DispositionMailbox::default();
                    let generation = mailbox.begin();
                    let response = mailbox.wait_with_fallback(generation, Duration::ZERO, fallback);
                    assert_eq!(response, None);
                    assert_eq!(native.resolve(key, state, response), fallback);
                    assert!(!mailbox.complete(generation, KeyDisposition::Consume));
                    assert!(!mailbox.complete(generation, KeyDisposition::Defer));
                    assert_eq!(
                        mailbox.complete(generation, KeyDisposition::Forward),
                        fallback == KeyDisposition::Forward
                    );
                }
            }
        }
    }

    #[test]
    fn mouse_button_edges_use_distinct_native_pairing_slots() {
        for (down_message, up_message, data, expected_slot, name) in [
            (WM_LBUTTONDOWN, WM_LBUTTONUP, 0, 1, "mouse_left"),
            (WM_RBUTTONDOWN, WM_RBUTTONUP, 0, 2, "mouse_right"),
            (WM_MBUTTONDOWN, WM_MBUTTONUP, 0, 4, "mouse_middle"),
            (WM_XBUTTONDOWN, WM_XBUTTONUP, 1 << 16, 5, "mouse_x1"),
            (WM_XBUTTONDOWN, WM_XBUTTONUP, 2 << 16, 6, "mouse_x2"),
        ] {
            let (slot, down) = mouse_button_input(down_message, data, 123).unwrap();
            let (up_slot, up) = mouse_button_input(up_message, data, 124).unwrap();
            assert_eq!(slot, expected_slot);
            assert_eq!(up_slot, slot);
            assert_eq!(down.key, up.key);
            assert_eq!(down.key.as_str(), name);
            assert_eq!(down.character, None);
            assert_eq!(down.state, KeyState::Down);
            assert_eq!(up.state, KeyState::Up);
            let mut decisions = NativeKeyDecisions::default();
            assert_eq!(
                decisions.resolve(slot, down.state, Some(KeyDisposition::Consume)),
                KeyDisposition::Consume
            );
            assert_eq!(
                decisions.resolve(slot, up.state, None),
                KeyDisposition::Consume
            );
        }
        assert!(mouse_button_input(WM_MOUSEMOVE, 1 << 16, 0).is_none());
        assert!(mouse_button_input(WM_XBUTTONDOWN, 257 << 16, 0).is_none());
        assert!(is_our_input(input::INJECTED_TAG));
    }

    #[test]
    fn native_timeout_preserves_consumed_repeat_and_release() {
        let mut decisions = NativeKeyDecisions::default();
        let d = 0x44;
        assert_eq!(
            decisions.resolve(d, KeyState::Down, Some(KeyDisposition::Consume)),
            KeyDisposition::Consume
        );
        assert_eq!(
            decisions.resolve(d, KeyState::Down, None),
            KeyDisposition::Consume
        );
        assert_eq!(
            decisions.resolve(d, KeyState::Up, None),
            KeyDisposition::Consume
        );
        // A new press has no cached decision and still fails open.
        assert_eq!(
            decisions.resolve(d, KeyState::Down, None),
            KeyDisposition::Forward
        );
        // The engine may still remember Consume after its first response was
        // late; native pairing follows the press actually delivered to Windows.
        assert_eq!(
            decisions.resolve(d, KeyState::Down, Some(KeyDisposition::Consume)),
            KeyDisposition::Forward
        );
        assert_eq!(
            decisions.resolve(d, KeyState::Up, Some(KeyDisposition::Consume)),
            KeyDisposition::Forward
        );
    }

    #[test]
    fn native_timeout_does_not_swallow_forwarded_or_unrelated_keys() {
        let mut decisions = NativeKeyDecisions::default();
        assert_eq!(
            decisions.resolve(0x44, KeyState::Down, Some(KeyDisposition::Consume)),
            KeyDisposition::Consume
        );
        assert_eq!(
            decisions.resolve(0x41, KeyState::Down, Some(KeyDisposition::Forward)),
            KeyDisposition::Forward
        );
        assert_eq!(
            decisions.resolve(0x41, KeyState::Down, None),
            KeyDisposition::Forward
        );
        assert_eq!(
            decisions.resolve(0x41, KeyState::Up, None),
            KeyDisposition::Forward
        );
        assert_eq!(
            decisions.resolve(0x44, KeyState::Up, None),
            KeyDisposition::Consume
        );
    }

    #[test]
    fn a_disconnected_hook_backs_off_failed_recovery() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(sender);
        let mut hook = HookThread {
            receiver,
            mailbox: Arc::new(DispositionMailbox::default()),
            injection: Arc::new(InjectionQueue::default()),
            pending: None,
            thread_id: 0,
            worker: None,
            retry_after: Some(Instant::now() + Duration::from_secs(30)),
        };
        assert!(hook.next_event().is_none());
        assert!(
            hook.worker.is_none(),
            "backoff must not spawn a native thread"
        );
    }

    #[test]
    #[ignore = "native hook lifecycle; run alone, waits for the 30-second recovery timer"]
    fn native_hook_recovers_removed_handles_and_session_state() {
        let mut hook = HookThread::start().unwrap();
        let thread_id = hook.thread_id;
        native::post_thread_message(thread_id, TEST_RETIRE_HOOKS_MESSAGE, 0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(35);
        let mut periodic_reset_received = false;
        while !TEST_HOOKS_RETIRED.load(Ordering::Acquire)
            || TEST_RENEWALS.load(Ordering::Acquire) == 0
            || !periodic_reset_received
        {
            assert!(
                Instant::now() < deadline,
                "periodic renewal did not replace removed hooks"
            );
            match hook.next_event() {
                Some(BackendEvent::InputStateReset) => periodic_reset_received = true,
                Some(BackendEvent::Input(_)) => {
                    hook.set_disposition(KeyDisposition::Forward).unwrap();
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            hook.thread_id, thread_id,
            "renewal must reuse the owner thread"
        );
        request_renewal(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(
                Instant::now() < deadline,
                "session recovery did not reset input state"
            );
            match hook.next_event() {
                Some(BackendEvent::InputStateReset) => break,
                Some(BackendEvent::Input(_)) => {
                    hook.set_disposition(KeyDisposition::Forward).unwrap()
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        // Exercise the distinct stopped-worker path, not just handle renewal.
        hook.stop().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(
                Instant::now() < deadline,
                "disconnected hook was not restarted"
            );
            match hook.next_event() {
                Some(BackendEvent::InputStateReset) => break,
                Some(BackendEvent::Input(_)) => {
                    hook.set_disposition(KeyDisposition::Forward).unwrap()
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert_ne!(hook.thread_id, 0);
        hook.stop().unwrap();
    }

    fn percentiles(mut samples: Vec<u128>) -> (u128, u128, u128) {
        samples.sort_unstable();
        let last = samples.len() - 1;
        (
            samples[last * 50 / 100],
            samples[last * 95 / 100],
            samples[last * 99 / 100],
        )
    }

    #[test]
    #[ignore = "native release performance probe"]
    fn physical_pointer_store_performance_probe() {
        const SAMPLES: usize = 60;
        const MOVES: usize = 8_000;

        fn legacy_store(point: Point) {
            let x = point.x as i32 as u32 as u64;
            let y = point.y as i32 as u32 as u64;
            POINTER_SEQUENCE.fetch_add(1, Ordering::Release);
            LATEST_POINTER.store(x | (y << 32), Ordering::Relaxed);
            POINTER_SEQUENCE.fetch_add(1, Ordering::Release);
            if POINTER_WAKE_ENABLED.load(Ordering::Relaxed) && mark_pointer_pending() {
                wake_owner();
            }
        }

        POINTER_WAKE_ENABLED.store(false, Ordering::Release);
        let mut current = Vec::with_capacity(SAMPLES);
        let mut legacy = Vec::with_capacity(SAMPLES);
        for sample in 0..SAMPLES + 4 {
            let measure = |store: fn(Point)| {
                let started = Instant::now();
                for index in 0..MOVES {
                    store(black_box(Point::new(index as f64, (index ^ sample) as f64)));
                }
                started.elapsed().as_nanos()
            };
            let (current_ns, legacy_ns) = if sample % 2 == 0 {
                (measure(store_latest_pointer), measure(legacy_store))
            } else {
                let legacy_ns = measure(legacy_store);
                (measure(store_latest_pointer), legacy_ns)
            };
            if sample >= 4 {
                current.push(current_ns);
                legacy.push(legacy_ns);
            }
        }
        let current = percentiles(current);
        let legacy = percentiles(legacy);
        println!(
            "pointer_store_8khz current_p50={}ns current_p95={}ns current_p99={}ns legacy_p50={}ns legacy_p95={}ns legacy_p99={}ns",
            current.0, current.1, current.2, legacy.0, legacy.1, legacy.2
        );
    }

    #[test]
    fn menu_mask_is_needed_only_for_consumed_non_modifier_down_with_forwarded_alt() {
        let mut alt = ForwardedAlt::default();
        assert!(!alt.observe(
            VK_LMENU_VALUE,
            KeyState::Down,
            false,
            true,
            KeyDisposition::Forward
        ));
        assert!(!alt.observe(0x48, KeyState::Down, false, false, KeyDisposition::Forward));
        assert!(!alt.observe(0x45, KeyState::Down, true, false, KeyDisposition::Consume));
        assert!(alt.observe(0x45, KeyState::Down, false, false, KeyDisposition::Consume));
        assert!(!alt.observe(0x45, KeyState::Up, false, false, KeyDisposition::Consume));
        assert!(!alt.observe(
            VK_LMENU_VALUE,
            KeyState::Up,
            false,
            true,
            KeyDisposition::Forward
        ));
        assert!(!alt.observe(0x45, KeyState::Down, false, false, KeyDisposition::Consume));
    }

    #[test]
    fn deferred_compatibility_disposition_is_treated_as_forwarded_alt() {
        let mut alt = ForwardedAlt::default();
        assert!(!alt.observe(
            VK_RMENU_VALUE,
            KeyState::Down,
            false,
            true,
            KeyDisposition::Defer
        ));
        assert!(alt.observe(0x45, KeyState::Down, false, false, KeyDisposition::Consume));
    }

    #[test]
    fn disposition_is_delivered_to_the_exact_waiting_event() {
        let (_event_tx, event_rx) = mpsc::channel();
        let mailbox = Arc::new(DispositionMailbox::default());
        let generation = mailbox.begin();
        let mut hook = HookThread {
            receiver: event_rx,
            mailbox: Arc::clone(&mailbox),
            injection: Arc::new(InjectionQueue::default()),
            pending: Some(generation),
            thread_id: 0,
            worker: None,
            retry_after: None,
        };

        hook.set_disposition(KeyDisposition::Consume).unwrap();
        assert_eq!(
            mailbox.wait(generation, Duration::ZERO),
            Some(KeyDisposition::Consume)
        );
        assert!(hook.pending.is_none());
    }

    #[test]
    fn a_timed_out_disposition_rejects_late_acknowledgement() {
        let (_event_tx, event_rx) = mpsc::channel();
        let mailbox = Arc::new(DispositionMailbox::default());
        let generation = mailbox.begin();
        assert_eq!(mailbox.wait(generation, Duration::ZERO), None);
        let mut hook = HookThread {
            receiver: event_rx,
            mailbox,
            injection: Arc::new(InjectionQueue::default()),
            pending: Some(generation),
            thread_id: 0,
            worker: None,
            retry_after: None,
        };

        assert!(hook.set_disposition(KeyDisposition::Forward).is_err());
        assert!(hook.pending.is_none());
    }

    #[test]
    fn shutdown_releases_pending_disposition_and_rejects_new_callbacks() {
        let (sender, receiver) = mpsc::sync_channel(4);
        let mailbox = Arc::new(DispositionMailbox::default());
        let callback_mailbox = Arc::clone(&mailbox);
        let (completed, result) = mpsc::channel();
        let callback = std::thread::spawn(move || {
            EVENT_SINK.with(|sink| {
                *sink.borrow_mut() = Some(EventSink {
                    sender,
                    mailbox: callback_mailbox,
                });
            });
            let event = || BackendEvent::Warning("shutdown callback".into());
            let (mailbox, generation) = begin_disposition(event()).unwrap();
            completed
                .send(mailbox.wait(generation, Duration::from_secs(5)))
                .unwrap();
            assert!(begin_disposition(event()).is_none());
            EVENT_SINK.with(|sink| sink.borrow_mut().take());
        });
        let mut hook = HookThread {
            receiver,
            mailbox,
            injection: Arc::new(InjectionQueue::default()),
            pending: None,
            thread_id: 0,
            worker: None,
            retry_after: None,
        };
        let event = hook.receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        hook.pending = event.generation;
        hook.close_dispositions();
        assert_eq!(result.recv_timeout(Duration::from_secs(1)).unwrap(), None);
        callback.join().unwrap();
        assert!(hook.pending.is_none());
        assert!(hook.receiver.try_recv().is_err());
        assert!(
            !hook
                .mailbox
                .complete(event.generation.unwrap(), KeyDisposition::Forward)
        );
    }

    #[test]
    fn a_full_event_queue_fails_open_without_waiting() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        assert!(try_deliver(
            &sender,
            Envelope {
                event: BackendEvent::Warning("first".into()),
                generation: None,
            }
        ));

        let started = Instant::now();
        assert!(!try_deliver(
            &sender,
            Envelope {
                event: BackendEvent::Warning("second".into()),
                generation: None,
            }
        ));
        assert!(started.elapsed() < Duration::from_millis(10));
    }

    #[test]
    fn injection_queue_coalesces_wakes_and_preserves_order() {
        let queue = InjectionQueue::default();
        let posts = Cell::new(0);
        let request = || InjectionRequest::MouseButton {
            button: MouseButton::Left,
            action: ButtonAction::Click,
        };

        let post = |_| {
            posts.set(posts.get() + 1);
            Ok(())
        };
        let first = queue.submit(request(), post).unwrap();
        let second = queue.submit(request(), post).unwrap();
        assert_eq!(posts.get(), 1, "one wake drains the whole pending burst");
        assert_eq!(queue.take_next().unwrap().generation, first);
        assert_eq!(queue.take_next().unwrap().generation, second);
        assert!(queue.take_next().is_none());

        let third = queue.submit(request(), post).unwrap();
        assert_eq!(posts.get(), 2);
        assert_eq!(queue.take_next().unwrap().generation, third);
        assert!(queue.take_next().is_none());
    }

    #[test]
    fn injection_queue_is_bounded_and_a_failed_wake_rolls_back() {
        let queue = InjectionQueue::default();
        let request = || InjectionRequest::MouseButton {
            button: MouseButton::Left,
            action: ButtonAction::Click,
        };

        let failed = queue.submit(request(), |_| Err("post failed".into()));
        assert!(matches!(
            failed,
            Err((_, InjectionSubmissionFailure::Post(_)))
        ));
        assert_eq!(queue.abandon_pending(), 0);

        for _ in 0..MAX_PENDING_INJECTIONS {
            queue.submit(request(), |_| Ok(())).unwrap();
        }
        assert!(matches!(
            queue.submit(request(), |_| Ok(())),
            Err((_, InjectionSubmissionFailure::Full))
        ));
        assert_eq!(queue.abandon_pending(), MAX_PENDING_INJECTIONS);
    }

    #[test]
    #[ignore = "native performance probe"]
    fn native_performance_probe_hook_queue_and_disposition() {
        const WARMUP: usize = 5_000;
        const SAMPLES: usize = 20_000;
        let request = || InjectionRequest::MouseButton {
            button: MouseButton::Left,
            action: ButtonAction::Click,
        };

        let queue = InjectionQueue::default();
        let mut queue_samples = Vec::with_capacity(SAMPLES);
        for sample in 0..WARMUP + SAMPLES {
            let started = Instant::now();
            black_box(queue.submit(request(), |_| Ok(())).unwrap());
            black_box(queue.take_next().unwrap());
            assert!(queue.take_next().is_none());
            if sample >= WARMUP {
                queue_samples.push(started.elapsed().as_nanos());
            }
        }
        let (queue_p50, queue_p95, queue_p99) = percentiles(queue_samples);

        let mailbox = Arc::new(DispositionMailbox::default());
        let responder_mailbox = Arc::clone(&mailbox);
        let (generation_tx, generation_rx) = mpsc::sync_channel(1);
        let responder = std::thread::spawn(move || {
            while let Ok(generation) = generation_rx.recv() {
                responder_mailbox.complete(generation, KeyDisposition::Consume);
            }
        });
        let mut disposition_samples = Vec::with_capacity(SAMPLES);
        for sample in 0..WARMUP + SAMPLES {
            let generation = mailbox.begin();
            let started = Instant::now();
            generation_tx.send(generation).unwrap();
            assert_eq!(
                mailbox.wait(generation, Duration::from_secs(1)),
                Some(KeyDisposition::Consume)
            );
            if sample >= WARMUP {
                disposition_samples.push(started.elapsed().as_nanos());
            }
        }
        drop(generation_tx);
        responder.join().unwrap();
        let (disposition_p50, disposition_p95, disposition_p99) = percentiles(disposition_samples);
        println!(
            "native_hook samples={SAMPLES} queue_p50={queue_p50}ns queue_p95={queue_p95}ns queue_p99={queue_p99}ns disposition_p50={disposition_p50}ns disposition_p95={disposition_p95}ns disposition_p99={disposition_p99}ns"
        );
    }

    #[test]
    fn only_our_tag_is_ignored_not_other_injected_input() {
        assert!(is_our_input(input::INJECTED_TAG));
        assert!(!is_our_input(0));
        assert!(!is_our_input(0x1234_5678));
    }

    #[test]
    fn pressed_state_changes_only_on_physical_key_edges() {
        const VK_F: u32 = 0x46;
        PRESSED.with(|pressed| pressed.set([0; 4]));

        assert!(!update_pressed_state(VK_F, KeyState::Down));
        // Foreground changes and pause/resume do not touch this state, so the
        // next Down remains an auto-repeat until the matching Up arrives.
        assert!(update_pressed_state(VK_F, KeyState::Down));
        assert!(!update_pressed_state(VK_F, KeyState::Up));
        assert!(!update_pressed_state(VK_F, KeyState::Down));
        assert!(!update_pressed_state(VK_F, KeyState::Up));
    }

    #[test]
    fn pointer_burst_uses_one_latest_value_slot() {
        POINTER_WAKE_ENABLED.store(true, Ordering::Release);
        POINTER_PENDING.store(0, Ordering::Release);
        assert!(mark_pointer_pending());
        assert!(
            !mark_pointer_pending(),
            "an existing pending move must not wake twice"
        );

        POINTER_PENDING.store(0, Ordering::Release);
        store_latest_pointer(Point::new(-300.0, 100.0));
        store_latest_pointer(Point::new(1920.0, 1080.0));
        assert_eq!(take_latest_pointer(), Some(Point::new(1920.0, 1080.0)));
        assert_eq!(take_latest_pointer(), None);

        // A repeated edge position is still a real native event.
        store_latest_pointer(Point::new(1920.0, 1080.0));
        assert_eq!(take_latest_pointer(), Some(Point::new(1920.0, 1080.0)));
        POINTER_WAKE_ENABLED.store(false, Ordering::Release);
    }

    #[test]
    fn idle_pointer_updates_latest_value_without_waking_engine() {
        POINTER_WAKE_ENABLED.store(false, Ordering::Release);
        POINTER_PENDING.store(0, Ordering::Release);
        store_latest_pointer(Point::new(321.0, 654.0));
        assert_eq!(POINTER_PENDING.load(Ordering::Acquire), 0);
    }
}

#[cfg(test)]
mod pointer_mailbox_loom_tests {
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicU64, Ordering, fence};
    use loom::thread;

    struct Mailbox {
        pending: AtomicU64,
        sequence: AtomicU64,
        value: AtomicU64,
    }

    impl Mailbox {
        fn new() -> Self {
            Self {
                pending: AtomicU64::new(0),
                sequence: AtomicU64::new(0),
                value: AtomicU64::new(0),
            }
        }

        fn store(&self, value: u64) {
            let odd = self.sequence.load(Ordering::Relaxed).wrapping_add(1) | 1;
            self.sequence.store(odd, Ordering::Relaxed);
            fence(Ordering::Release);
            self.value.store(value, Ordering::Relaxed);
            fence(Ordering::Release);
            self.sequence.store(odd.wrapping_add(1), Ordering::Relaxed);
            self.pending.fetch_add(1, Ordering::Release);
        }

        fn take(&self) -> Option<(u64, u64)> {
            if self.pending.load(Ordering::Acquire) == 0
                || self.pending.swap(0, Ordering::Acquire) == 0
            {
                return None;
            }
            loop {
                let before = self.sequence.load(Ordering::Acquire);
                if before & 1 != 0 {
                    thread::yield_now();
                    continue;
                }
                let value = self.value.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                let after = self.sequence.load(Ordering::Relaxed);
                if before == after {
                    return Some((after, value));
                }
            }
        }
    }

    #[test]
    fn pointer_mailbox_orderings_never_pair_a_value_with_the_wrong_sequence() {
        loom::model(|| {
            let mailbox = Arc::new(Mailbox::new());
            mailbox.store(1);

            let writer_mailbox = Arc::clone(&mailbox);
            let writer = thread::spawn(move || writer_mailbox.store(2));
            let reader_mailbox = Arc::clone(&mailbox);
            let reader = thread::spawn(move || reader_mailbox.take());

            let first = reader.join().expect("reader should not panic");
            writer.join().expect("writer should not panic");
            let second = mailbox.take();

            let mut saw_latest = false;
            for (sequence, value) in [first, second].into_iter().flatten() {
                assert_eq!(sequence & 1, 0);
                assert_eq!(value, sequence / 2);
                saw_latest |= value == 2;
            }
            assert!(saw_latest, "the second store must not be lost");
        });
    }
}
