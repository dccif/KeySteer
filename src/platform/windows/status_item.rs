//! Native Windows notification-area controls on a dedicated UI thread.
//!
//! `TrackPopupMenu` runs a modal loop. Keeping the tray window on its own
//! thread prevents that loop from blocking keyboard-disposition handshakes.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TDCBF_OK_BUTTON, TDF_SIZE_TO_CONTENT,
    TDF_USE_COMMAND_LINKS, TDF_USE_HICON_MAIN, TaskDialogIndirect,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, HCURSOR, HICON, IDI_APPLICATION, IDYES, LoadIconW, MB_ICONERROR,
    MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_YESNO, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MSG, MessageBoxW, PostMessageW, RegisterWindowMessageW, SW_SHOWNORMAL,
    SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_CANCELMODE, WM_DISPLAYCHANGE, WM_LBUTTONUP,
    WM_NULL, WM_QUIT, WM_RBUTTONUP, WM_SETTINGCHANGE, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT,
    WTS_REMOTE_CONNECT, WTS_SESSION_UNLOCK,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::api::Autostart;
use crate::api::backend::{BackendEvent, UpdateCheckResult, UpdateProgress};
use crate::support::worker::WorkerJoin;

use super::EventSender;

const CALLBACK_MESSAGE: u32 = WM_APP + 0x4E;
const ICON_ID: u32 = 1;
const APP_ICON_RESOURCE_ID: usize = 1;
const CMD_TOGGLE: i32 = 1;
const CMD_RELOAD: i32 = 2;
const CMD_CONFIG_SIMULATOR: i32 = 3;
const CMD_AUTOSTART: i32 = 4;
const CMD_CHECK_UPDATES: i32 = 5;
const CMD_ABOUT: i32 = 6;
const CMD_QUIT: i32 = 7;
const ABOUT_REPOSITORY_BUTTON: i32 = 1001;

pub(super) static SENDER: OnceLock<Mutex<Option<EventSender>>> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(true);
static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);
static APPEARANCE_CHANGED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static ICON_INSTALLED: AtomicBool = AtomicBool::new(false);
static NATIVE_DIALOG_VISIBLE: AtomicBool = AtomicBool::new(false);
static UPDATE_MENU_STATE: OnceLock<Mutex<UpdateMenuState>> = OnceLock::new();
const NATIVE_DIALOG_THREAD_STACK_BYTES: usize = 256 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum UpdateMenuState {
    #[default]
    Idle,
    Checking,
    Downloading {
        latest: String,
        percent: u8,
    },
    Downloaded {
        latest: String,
    },
    UpToDate {
        current: String,
    },
    Failed,
}

struct NativeDialogGuard;

#[derive(Clone, Copy)]
enum DialogButtons {
    Ok,
    YesNo,
    Repository,
}

impl NativeDialogGuard {
    fn acquire() -> Option<Self> {
        NATIVE_DIALOG_VISIBLE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self)
    }
}

impl Drop for NativeDialogGuard {
    fn drop(&mut self) {
        NATIVE_DIALOG_VISIBLE.store(false, Ordering::Release);
    }
}

pub struct StatusItem {
    thread_id: u32,
    hwnd: HWND,
    worker: Option<WorkerJoin>,
}

const TRAY_STOP_TIMEOUT: Duration = Duration::from_secs(2);

impl StatusItem {
    pub(super) fn request_text_prompt(
        &self,
        prompt: crate::api::window_presets::TextPrompt,
    ) -> Result<(), String> {
        super::text_prompt::request(self.hwnd, prompt)
    }
    pub(super) fn cancel_text_prompt(&self, id: u64) {
        if let Err(error) = super::text_prompt::cancel(self.hwnd, id) {
            crate::report_error!("windows-dialog", "{error}");
        }
    }
    pub(super) fn release_text_prompt(&self) {
        if let Err(error) = super::text_prompt::release(self.hwnd) {
            crate::report_error!("windows-input", "Cannot release editor: {error}");
        }
    }
    pub fn new(sender: EventSender) -> Result<Self, String> {
        set_update_menu_state(UpdateMenuState::Idle);
        *SENDER
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(sender);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let mut worker = WorkerJoin::spawn(
            "Windows tray",
            std::thread::Builder::new().name("keysteer-tray".into()),
            move || tray_thread(ready_tx),
        )
        .inspect_err(|_| {
            clear_sender();
        })?;
        match worker.wait_ready(&ready_rx, TRAY_STOP_TIMEOUT) {
            Ok(Ok((thread_id, hwnd))) => Ok(Self {
                thread_id,
                hwnd: HWND(hwnd as *mut _),
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                if let Err(cleanup) = worker.join_timeout(TRAY_STOP_TIMEOUT) {
                    crate::report_error!("windows-tray", "tray startup cleanup failed: {cleanup}");
                }
                clear_sender();
                Err(error)
            }
            Err(error) => {
                if let Err(cleanup) = worker.join_timeout(TRAY_STOP_TIMEOUT) {
                    crate::report_error!("windows-tray", "tray startup cleanup failed: {cleanup}");
                }
                clear_sender();
                Err(error)
            }
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        ENABLED.store(enabled, Ordering::Release);
    }

    pub fn take_display_changed(&self) -> bool {
        DISPLAY_CHANGED.swap(false, Ordering::AcqRel)
    }

    pub fn take_appearance_changed(&self) -> bool {
        APPEARANCE_CHANGED.swap(false, Ordering::AcqRel)
    }

    pub fn stop(&mut self) -> Result<(), String> {
        let now = Instant::now();
        let deadline = now.checked_add(TRAY_STOP_TIMEOUT).unwrap_or(now);
        self.stop_until(deadline)
    }

    pub fn stop_until(&mut self, deadline: Instant) -> Result<(), String> {
        if self.worker.is_none() {
            clear_sender();
            return Ok(());
        }
        let mut posted = false;
        if self.thread_id != 0 {
            if !self.hwnd.is_invalid() {
                // SAFETY: `hwnd` belongs to the tray thread; WM_CANCELMODE has
                // no borrowed payload and only ends a possible menu loop.
                let _ =
                    unsafe { PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0)) };
            }
            match super::native::post_thread_message(self.thread_id, WM_QUIT, 0) {
                Ok(()) => posted = true,
                Err(error) => {
                    crate::report_error!("windows-tray", "cannot request tray shutdown: {error}")
                }
            }
        }
        let result = self
            .worker
            .as_mut()
            .map_or(Ok(()), |worker| worker.join_until(deadline));
        if result.is_ok() {
            self.worker.take();
            self.thread_id = 0;
            self.hwnd = HWND::default();
        }
        clear_sender();
        if !posted && result.is_ok() {
            return Err("Windows rejected the tray shutdown wake-up".into());
        }
        result
    }
}

pub(super) fn set_update_progress(progress: &UpdateProgress) {
    let state = match progress {
        UpdateProgress::Checking => UpdateMenuState::Checking,
        UpdateProgress::Downloading { latest, percent } => UpdateMenuState::Downloading {
            latest: latest.clone(),
            percent: (*percent).min(100),
        },
    };
    set_update_menu_state(state);
}

impl Drop for StatusItem {
    fn drop(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(WorkerJoin::shutdown_failure_was_returned)
        {
            clear_sender();
            return;
        }
        if let Err(error) = self.stop() {
            crate::support::logging::report_error("windows-tray", &error);
        }
    }
}

fn tray_thread(ready: std::sync::mpsc::SyncSender<Result<(u32, isize), String>>) {
    let window = match create_window() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let hwnd = window.raw();
    if !add_icon(hwnd) {
        crate::report_warning!(
            "windows-tray",
            "Shell_NotifyIconW could not add the notification-area icon"
        );
    }
    let thread_id = super::native::current_thread_id();
    if ready.send(Ok((thread_id, hwnd.0 as isize))).is_err() {
        destroy_window(window);
        return;
    }

    let session_notifications = match super::native::SessionNotifications::new(&window) {
        Ok(notifications) => Some(notifications),
        Err(error) => {
            crate::report_error!("windows-events", "{error}");
            None
        }
    };

    let mut message = MSG::default();
    loop {
        let status = super::native::get_window_message(&mut message);
        if status == 0 {
            break;
        }
        if status == -1 {
            let last_error = std::io::Error::last_os_error();
            crate::support::logging::report_error(
                "windows-tray",
                format!("GetMessageW failed: {last_error}"),
            );
            break;
        }
        if super::text_prompt::dispatch(&message) {
            continue;
        }
        // SAFETY: `message` was initialized by GetMessageW and is dispatched
        // synchronously on this same tray thread.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    super::text_prompt::shutdown();
    drop(session_notifications);
    destroy_window(window);
}

fn create_window() -> Result<super::native::OwnedWindow, String> {
    // SAFETY: the static message name is NUL-terminated and lives forever.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    if taskbar_created == 0 {
        return Err("RegisterWindowMessageW(TaskbarCreated) failed".into());
    }
    TASKBAR_CREATED.store(taskbar_created, Ordering::Release);
    let instance = super::native::current_module()
        .map_err(|error| format!("GetModuleHandleW failed: {error}"))?;
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: w!("KeySteerStatusWindow"),
        hIcon: load_app_icon(),
        hIconSm: load_app_icon(),
        hCursor: HCURSOR::default(),
        ..Default::default()
    };
    super::native::register_window_class(&class)?;
    super::native::create_owned_window(super::native::OwnedWindowSpec::Status)
}

fn destroy_window(window: super::native::OwnedWindow) {
    let hwnd = window.raw();
    if ICON_INSTALLED.swap(false, Ordering::AcqRel) {
        // SAFETY: `hwnd` owns the icon identified by `icon_data`; NIM_DELETE
        // does not retain the stack structure.
        if !unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd)) }.as_bool() {
            crate::report_error!(
                "windows-tray",
                "cannot remove the notification-area icon during shutdown"
            );
        }
    }
    if let Err(error) = window.destroy() {
        crate::report_error!("windows-tray", "cannot destroy tray event window: {error}");
    }
}

fn clear_sender() {
    if let Some(sender) = SENDER.get() {
        *sender.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let icon = load_app_icon();
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: CALLBACK_MESSAGE,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = "KeySteer".encode_utf16().collect();
    data.szTip[..tip.len()].copy_from_slice(&tip);
    data
}

fn load_app_icon() -> HICON {
    // SAFETY: the integer resource id is encoded using the Win32 MAKEINTRESOURCE
    // convention and the module handle remains live for the process.
    let embedded = unsafe {
        super::native::current_module().and_then(|module| {
            LoadIconW(
                Some(module.into()),
                PCWSTR(APP_ICON_RESOURCE_ID as *const u16),
            )
        })
    };
    embedded
        // SAFETY: IDI_APPLICATION is a system-owned shared icon; no destroy is
        // required or permitted for the returned handle.
        .or_else(|_| unsafe { LoadIconW(None, IDI_APPLICATION) })
        .unwrap_or_else(|error| {
            crate::report_warning!("windows-tray", "cannot load application icon: {error}");
            HICON::default()
        })
}

fn add_icon(hwnd: HWND) -> bool {
    // SAFETY: icon_data is fully initialized and remains live for the
    // synchronous Shell_NotifyIconW copy.
    let installed = unsafe { Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd)) }.as_bool();
    // A failed recovery NIM_ADD does not prove that the previous icon vanished.
    // Preserve ownership until an explicit delete consumes it; successful adds
    // establish ownership for a newly created/taskbar-recreated icon.
    if installed {
        ICON_INSTALLED.store(true, Ordering::Release);
    }
    installed
}

pub(super) fn open_https_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") || url.contains('\0') {
        return Err("Windows refused an invalid HTTPS URL".into());
    }
    let url = HSTRING::from(url);
    // SAFETY: all strings are valid, live, NUL-terminated UTF-16 values for
    // the duration of the call. No owner HWND, parameters or working directory
    // are supplied. ShellExecuteW does not return an owned process handle.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &url,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!(
            "Windows could not open the default HTTPS browser (ShellExecuteW code {code})"
        ))
    }
}

pub(super) fn emit(event: BackendEvent) {
    let sender = SENDER
        .get()
        .and_then(|sender| sender.lock().ok())
        .and_then(|sender| sender.clone());
    if let Some(sender) = sender
        && sender.send(event).is_err()
    {
        crate::report_warning!("windows-tray", "tray event receiver is unavailable");
    }
}

fn show_menu(hwnd: HWND) {
    // SAFETY: CreatePopupMenu has no borrowed arguments; this function destroys
    // the returned menu before leaving.
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let toggle = if ENABLED.load(Ordering::Acquire) {
        w!("Pause")
    } else {
        w!("Resume")
    };
    let autostart_checked = match super::autostart::WindowsAutostart::new().is_enabled() {
        Ok(enabled) => enabled,
        Err(error) => {
            crate::support::logging::report_error("windows-autostart", error);
            false
        }
    };
    let autostart_flags = if autostart_checked {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let (update_title, update_enabled) = update_menu_entry();
    let update_title = wide(&update_title);
    let update_flags = if update_enabled {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    // SAFETY: `menu` remains live, all labels are static or NUL-terminated and
    // each AppendMenuW copies its data synchronously.
    let menu_result = unsafe {
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE as usize, toggle)
            .and_then(|_| {
                AppendMenuW(
                    menu,
                    MF_STRING,
                    CMD_RELOAD as usize,
                    w!("Reload Configuration"),
                )
            })
            .and_then(|_| {
                AppendMenuW(
                    menu,
                    MF_STRING,
                    CMD_CONFIG_SIMULATOR as usize,
                    w!("Configuration & Simulator..."),
                )
            })
            .and_then(|_| {
                AppendMenuW(
                    menu,
                    autostart_flags,
                    CMD_AUTOSTART as usize,
                    w!("Start at Login"),
                )
            })
            .and_then(|_| {
                AppendMenuW(
                    menu,
                    update_flags,
                    CMD_CHECK_UPDATES as usize,
                    PCWSTR(update_title.as_ptr()),
                )
            })
            .and_then(|_| AppendMenuW(menu, MF_STRING, CMD_ABOUT as usize, w!("About KeySteer...")))
            .and_then(|_| AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()))
            .and_then(|_| AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, w!("Quit KeySteer")))
    };
    if let Err(error) = menu_result {
        crate::support::logging::report_error(
            "windows-tray",
            format!("cannot build tray menu: {error}"),
        );
    }
    let point = super::input::cursor_position().unwrap_or_else(|error| {
        crate::support::logging::report_error("windows-tray", error);
        crate::api::geometry::Point::new(0.0, 0.0)
    });
    // SAFETY: `menu` and `hwnd` belong to this tray thread and remain live
    // throughout the modal call; no Rust pointer is retained.
    let (previous_foreground, command) = unsafe {
        let previous_foreground = GetForegroundWindow();
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            point.x.round() as i32,
            point.y.round() as i32,
            None,
            hwnd,
            None,
        );
        (previous_foreground, command)
    };
    // SAFETY: menu and hwnd were created by this tray thread and remain valid
    // through this cleanup; the foreground HWND is only compared/restored.
    unsafe {
        if let Err(error) = DestroyMenu(menu) {
            crate::report_error!("windows-tray", "cannot destroy tray menu: {error}");
        }
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        if !previous_foreground.is_invalid() && GetForegroundWindow() == hwnd {
            let _ = SetForegroundWindow(previous_foreground);
        }
    }
    match command.0 {
        CMD_TOGGLE => emit(BackendEvent::ToggleEnabled),
        CMD_RELOAD => emit(BackendEvent::ReloadConfig),
        CMD_CONFIG_SIMULATOR => emit(BackendEvent::OpenConfigSimulator),
        CMD_AUTOSTART => emit(BackendEvent::ToggleAutostart),
        CMD_CHECK_UPDATES => emit(BackendEvent::CheckForUpdates),
        CMD_ABOUT => present_about(),
        CMD_QUIT => emit(BackendEvent::Quit),
        _ => {}
    }
}

pub(super) fn present_update_result(result: &UpdateCheckResult) -> Result<(), String> {
    set_update_result(result);
    let Some(guard) = NativeDialogGuard::acquire() else {
        return Ok(());
    };
    let result = result.clone();
    std::thread::Builder::new()
        .name("keysteer-update-ui".into())
        .stack_size(NATIVE_DIALOG_THREAD_STACK_BYTES)
        .spawn(move || {
            let _guard = guard;
            let presentation = match result {
                UpdateCheckResult::UpdateDownloaded {
                    current,
                    latest,
                    path,
                    ..
                } => show_message(
                        "KeySteer Update",
                        &format!(
                            "KeySteer {latest} was downloaded successfully.\n\nThe updater will verify the new executable's signature and require the same publisher certificate as KeySteer {current}, then restart KeySteer. If startup fails, the previous version is restored.\n\nInstall and restart now?\n\nDownloaded to:\n{}",
                            path.display()
                        ),
                        false,
                        DialogButtons::YesNo,
                    )
                    .and_then(|install| {
                        if !install {
                            return Ok(());
                        }
                        match super::update_installer::prepare_and_launch(&path, &latest) {
                            Ok(()) => {
                                emit(BackendEvent::Quit);
                                Ok(())
                            }
                            Err(error) => show_message(
                                "KeySteer Update",
                                &format!(
                                    "Automatic installation was not started, and the current KeySteer was not changed.\n\n{error}\n\nOpen the download folder for manual installation?"
                                ),
                                true,
                                DialogButtons::YesNo,
                            )
                            .and_then(|open| {
                                if open {
                                    open_download_folder(&path)
                                } else {
                                    Ok(())
                                }
                            }),
                        }
                    }),
                UpdateCheckResult::UpToDate { current } => show_message(
                        "KeySteer Update",
                        &format!("KeySteer {current} is already the latest version."),
                        false,
                        DialogButtons::Ok,
                    )
                .map(|_| ()),
                UpdateCheckResult::Failed(error) => {
                    show_message(
                        "KeySteer Update",
                        &format!("Could not check for updates.\n\n{error}"),
                        true,
                        DialogButtons::Ok,
                    )
                    .map(|_| ())
                }
            };
            if let Err(error) = presentation {
                crate::support::logging::report_error("windows-update", error);
            }
        })
        .map(|_| ())
        .map_err(|error| format!("cannot start Windows update UI: {error}"))
}

fn present_about() {
    let Some(guard) = NativeDialogGuard::acquire() else {
        return;
    };
    if let Err(error) = std::thread::Builder::new()
        .name("keysteer-about-ui".into())
        .stack_size(NATIVE_DIALOG_THREAD_STACK_BYTES)
        .spawn(move || {
            let _guard = guard;
            match show_message(
                "About KeySteer",
                &crate::platform::common::app_info::details(),
                false,
                DialogButtons::Repository,
            ) {
                Ok(true) => {
                    if let Err(error) =
                        open_https_url(crate::platform::common::app_info::REPOSITORY_URL)
                    {
                        crate::support::logging::report_error("windows-about", error);
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    crate::support::logging::report_error("windows-about", error);
                }
            }
        })
    {
        crate::support::logging::report_error(
            "windows-about",
            format!("cannot start Windows About UI: {error}"),
        );
    }
}

fn update_menu_state() -> &'static Mutex<UpdateMenuState> {
    UPDATE_MENU_STATE.get_or_init(|| Mutex::new(UpdateMenuState::Idle))
}

fn set_update_menu_state(state: UpdateMenuState) {
    *update_menu_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = state;
}

fn set_update_result(result: &UpdateCheckResult) {
    let state = match result {
        UpdateCheckResult::UpdateDownloaded { latest, .. } => UpdateMenuState::Downloaded {
            latest: latest.clone(),
        },
        UpdateCheckResult::UpToDate { current } => UpdateMenuState::UpToDate {
            current: current.clone(),
        },
        UpdateCheckResult::Failed(_) => UpdateMenuState::Failed,
    };
    set_update_menu_state(state);
}

fn update_menu_entry() -> (String, bool) {
    let state = update_menu_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    match &*state {
        UpdateMenuState::Idle => ("Check for Updates...".into(), true),
        UpdateMenuState::Checking => ("Checking for Updates...".into(), false),
        UpdateMenuState::Downloading { latest, percent } => (
            format!("Downloading KeySteer {latest}... {percent}%"),
            false,
        ),
        UpdateMenuState::Downloaded { latest } => (format!("KeySteer {latest} Downloaded"), true),
        UpdateMenuState::UpToDate { current } => {
            (format!("KeySteer {current} Is Up to Date"), true)
        }
        UpdateMenuState::Failed => ("Update Check Failed - Retry...".into(), true),
    }
}

fn show_message(
    title: &str,
    message: &str,
    is_error: bool,
    buttons: DialogButtons,
) -> Result<bool, String> {
    // A detached native dialog without an owner can remain inactive. This
    // hidden same-thread owner gives both MessageBox and Task Dialog a complete
    // modal lifetime while keeping the engine and tray threads unblocked.
    // SAFETY: the temporary owner and all UTF-16 buffers remain live through
    // the synchronous call; TaskDialog retains none of the supplied pointers,
    // and the same thread destroys the owner exactly once.
    let (response, destroy) = unsafe {
        let owner = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("KeySteer Dialog"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
        .map_err(|error| format!("cannot create Windows dialog owner: {error}"))?;
        let title = wide(title);
        let message = wide(message);
        let response = match buttons {
            DialogButtons::Repository => {
                let repository_title = wide("Open KeySteer on GitHub");
                let custom_buttons = [TASKDIALOG_BUTTON {
                    nButtonID: ABOUT_REPOSITORY_BUTTON,
                    pszButtonText: PCWSTR(repository_title.as_ptr()),
                }];
                let config = TASKDIALOGCONFIG {
                    cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
                    hwndParent: owner,
                    dwFlags: TDF_USE_COMMAND_LINKS | TDF_SIZE_TO_CONTENT | TDF_USE_HICON_MAIN,
                    dwCommonButtons: TDCBF_OK_BUTTON,
                    pszWindowTitle: PCWSTR(title.as_ptr()),
                    Anonymous1: TASKDIALOGCONFIG_0 {
                        // LoadIconW returns a shared resource, alive for the
                        // entire native dialog; it must not be destroyed here.
                        hMainIcon: load_app_icon(),
                    },
                    pszMainInstruction: PCWSTR(title.as_ptr()),
                    pszContent: PCWSTR(message.as_ptr()),
                    cButtons: custom_buttons.len() as u32,
                    pButtons: custom_buttons.as_ptr(),
                    nDefaultButton: 1,
                    ..Default::default()
                };
                let mut selected = 0;
                TaskDialogIndirect(&config, Some(&mut selected), None, None)
                    .map(|()| selected)
                    .map_err(|error| format!("cannot present Windows About dialog: {error}"))
            }
            DialogButtons::Ok | DialogButtons::YesNo => {
                let flags = (if matches!(buttons, DialogButtons::YesNo) {
                    MB_YESNO
                } else {
                    MB_OK
                }) | MB_SETFOREGROUND
                    | if is_error {
                        MB_ICONERROR
                    } else {
                        MB_ICONINFORMATION
                    };
                let selected = MessageBoxW(
                    Some(owner),
                    PCWSTR(message.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    flags,
                );
                (selected.0 != 0)
                    .then_some(selected.0)
                    .ok_or_else(|| "MessageBoxW could not present the dialog".to_string())
            }
        };
        let destroy = DestroyWindow(owner)
            .map_err(|error| format!("cannot destroy Windows update dialog owner: {error}"));
        (response, destroy)
    };
    let response = response?;
    destroy?;
    Ok(match buttons {
        DialogButtons::Ok => false,
        DialogButtons::YesNo => response == IDYES.0,
        DialogButtons::Repository => response == ABOUT_REPOSITORY_BUTTON,
    })
}

fn open_download_folder(download: &Path) -> Result<(), String> {
    let directory = download.parent().ok_or_else(|| {
        format!(
            "download path {} has no parent directory",
            download.display()
        )
    })?;
    std::process::Command::new("explorer.exe")
        .arg(directory)
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            format!(
                "Windows could not open the download folder {}: {error}",
                directory.display()
            )
        })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if resumes_input_capture(message, wparam.0 as u32) {
        if let Err(error) = super::input::hook::request_renewal(true) {
            crate::report_error!("windows-hook", "{error}");
        }
        return LRESULT(isize::from(message == WM_POWERBROADCAST));
    }
    let taskbar_created = TASKBAR_CREATED.load(Ordering::Acquire);
    if taskbar_created != 0 && message == taskbar_created {
        if !add_icon(hwnd) {
            crate::report_warning!(
                "windows-tray",
                "cannot restore tray icon after Explorer restart"
            );
        }
        return LRESULT(0);
    }
    match message {
        windows::Win32::UI::WindowsAndMessaging::WM_QUERYENDSESSION => {
            let (reply, saved) = std::sync::mpsc::channel();
            emit(BackendEvent::SaveWorkspace(reply));
            // Only the tray callback waits during system logout, never an input callback.
            if saved.recv_timeout(Duration::from_secs(3)).is_err() {
                crate::report_error!(
                    "mode-usage",
                    "Shutdown workspace checkpoint was not acknowledged"
                );
            }
            LRESULT(1)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_ENDSESSION if wparam.0 != 0 => {
            emit(BackendEvent::Quit);
            LRESULT(0)
        }
        super::text_prompt::MESSAGE => {
            super::text_prompt::process();
            LRESULT(0)
        }
        CALLBACK_MESSAGE => {
            match lparam.0 as u32 {
                // Left and right click have the same harmless behaviour. Pause
                // remains an explicit menu action instead of an accidental click.
                WM_LBUTTONUP | WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            DISPLAY_CHANGED.store(true, Ordering::Release);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            APPEARANCE_CHANGED.store(true, Ordering::Release);
            LRESULT(0)
        }
        _ => super::native::default_window_proc(hwnd, message, wparam, lparam),
    }
}

fn resumes_input_capture(message: u32, event: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_APMSUSPEND, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK,
    };
    (message == WM_POWERBROADCAST && matches!(event, PBT_APMRESUMEAUTOMATIC | PBT_APMSUSPEND))
        || (message == WM_WTSSESSION_CHANGE
            && matches!(
                event,
                WTS_SESSION_UNLOCK
                    | WTS_CONSOLE_CONNECT
                    | WTS_REMOTE_CONNECT
                    | WTS_SESSION_LOCK
                    | WTS_CONSOLE_DISCONNECT
                    | WTS_REMOTE_DISCONNECT
            ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_and_session_boundaries_request_input_recovery_for_all_keys() {
        assert!(resumes_input_capture(
            WM_POWERBROADCAST,
            PBT_APMRESUMEAUTOMATIC
        ));
        for event in [WTS_SESSION_UNLOCK, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT] {
            assert!(resumes_input_capture(WM_WTSSESSION_CHANGE, event));
        }
        assert!(!resumes_input_capture(WM_DISPLAYCHANGE, WTS_SESSION_UNLOCK));
        assert!(resumes_input_capture(
            WM_WTSSESSION_CHANGE,
            windows::Win32::UI::WindowsAndMessaging::WTS_SESSION_LOCK
        ));
        assert!(resumes_input_capture(
            WM_POWERBROADCAST,
            windows::Win32::UI::WindowsAndMessaging::PBT_APMSUSPEND
        ));
        for event in [
            windows::Win32::UI::WindowsAndMessaging::WTS_CONSOLE_DISCONNECT,
            windows::Win32::UI::WindowsAndMessaging::WTS_REMOTE_DISCONNECT,
        ] {
            assert!(resumes_input_capture(WM_WTSSESSION_CHANGE, event));
        }
        assert!(!resumes_input_capture(
            WM_POWERBROADCAST,
            windows::Win32::UI::WindowsAndMessaging::PBT_APMPOWERSTATUSCHANGE
        ));
    }

    #[test]
    fn menu_actions_use_the_backend_event_channel() {
        let (sender, receiver) = crate::platform::common::event_queue::channel();
        *SENDER.get_or_init(|| Mutex::new(None)).lock().unwrap() =
            Some(EventSender::without_wake(sender));
        emit(BackendEvent::ReloadConfig);
        assert!(matches!(
            receiver.recv().unwrap(),
            BackendEvent::ReloadConfig
        ));
        emit(BackendEvent::OpenConfigSimulator);
        assert!(matches!(
            receiver.recv().unwrap(),
            BackendEvent::OpenConfigSimulator
        ));
        emit(BackendEvent::CheckForUpdates);
        assert!(matches!(
            receiver.recv().unwrap(),
            BackendEvent::CheckForUpdates
        ));
        clear_sender();
    }

    #[test]
    fn native_dialog_is_single_instance_and_releases_its_guard() {
        let first = NativeDialogGuard::acquire().expect("first dialog should acquire the guard");
        for _ in 0..3 {
            assert!(NativeDialogGuard::acquire().is_none());
        }

        drop(first);
        assert!(NativeDialogGuard::acquire().is_some());
    }

    #[test]
    fn shell_url_launcher_rejects_non_https_and_embedded_nul() {
        assert!(open_https_url("file:///C:/Windows").is_err());
        assert!(open_https_url("https://example.invalid/\0payload").is_err());
    }

    #[test]
    fn update_menu_reports_checking_download_progress_and_completion() {
        set_update_progress(&UpdateProgress::Checking);
        assert_eq!(
            update_menu_entry(),
            ("Checking for Updates...".into(), false)
        );

        set_update_progress(&UpdateProgress::Downloading {
            latest: "0.6.0".into(),
            percent: 42,
        });
        assert_eq!(
            update_menu_entry(),
            ("Downloading KeySteer 0.6.0... 42%".into(), false)
        );

        set_update_result(&UpdateCheckResult::UpdateDownloaded {
            current: "0.5.0".into(),
            latest: "0.6.0".into(),
            path: "KeySteer.zip".into(),
            sha256: None,
        });
        assert_eq!(
            update_menu_entry(),
            ("KeySteer 0.6.0 Downloaded".into(), true)
        );
        set_update_menu_state(UpdateMenuState::Idle);
    }
}
