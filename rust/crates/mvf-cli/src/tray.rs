//! The notification-area icon of a user's agent: see the lines, open their logs, stop them, or end
//! the agent. It lives in the small process that started the agent, so a fault here costs no line.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetMessageW, IDI_APPLICATION, IDYES, KillTimer, LoadIconW, MB_ICONWARNING,
    MB_YESNO, MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};

const TRAY: u32 = WM_APP + 1;
const STATUS: usize = 1;
const LOGS: usize = 2;
const STOP: usize = 3;
const EXIT: usize = 4;

/// The message Explorer sends when it (re)creates the taskbar: the icon is added again.
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: a C struct for which all-zero is valid; the icon handles are loaded from this
    // executable (resource 1) or the system, and live as long as the process.
    unsafe {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = window;
        data.uID = 1;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY;
        data.hIcon = LoadIconW(
            GetModuleHandleW(std::ptr::null()),
            std::ptr::without_provenance(1),
        );
        if data.hIcon.is_null() {
            data.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        }
        for (to, from) in data.szTip.iter_mut().zip(wide("MVF agent")) {
            *to = from;
        }
        data
    }
}

fn mvf() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| "mvf.exe".into())
}

/// `mvf agent status` in a window that stays open.
fn show_status() {
    let _ = Command::new("cmd")
        .raw_arg(format!("/k \"\"{}\" agent status\"", mvf().display()))
        // CREATE_NEW_CONSOLE
        .creation_flags(0x0000_0010)
        .spawn();
}

fn open_logs() {
    let _ = Command::new("explorer").arg(super::line::root()).spawn();
}

/// Stopping a line stops production: asked first.
fn stop_lines(window: HWND) {
    let text = wide("Stop every line on this PC?");
    let title = wide("MVF agent");
    // SAFETY: two NUL-terminated strings that outlive the call.
    let answer = unsafe {
        MessageBoxW(
            window,
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONWARNING,
        )
    };
    if answer == IDYES {
        let _ = Command::new(mvf())
            .args(["agent", "stop", "--all"])
            // CREATE_NO_WINDOW
            .creation_flags(0x0800_0000)
            .spawn();
    }
}

fn menu(window: HWND) {
    // SAFETY: a menu created, shown and destroyed here; the strings are copied by AppendMenuW.
    let chosen = unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, STATUS, wide("Status").as_ptr());
        AppendMenuW(
            menu,
            MF_STRING,
            LOGS,
            wide("Open the lines folder").as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, STOP, wide("Stop all lines").as_ptr());
        AppendMenuW(
            menu,
            MF_STRING,
            EXIT,
            wide("Exit agent (lines keep running)").as_ptr(),
        );
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        // Without this the menu does not close when the user clicks elsewhere.
        SetForegroundWindow(window);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            at.x,
            at.y,
            0,
            window,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        chosen as usize
    };
    match chosen {
        STATUS => show_status(),
        LOGS => open_logs(),
        STOP => stop_lines(window),
        // SAFETY: ends this thread's message loop.
        EXIT => unsafe { PostQuitMessage(0) },
        _ => {}
    }
}

unsafe extern "system" fn handle(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == TRAY {
        match l as u32 {
            WM_RBUTTONUP => menu(window),
            WM_LBUTTONDBLCLK => show_status(),
            _ => {}
        }
        return 0;
    }
    if TASKBAR_CREATED.get() == Some(&message) {
        // SAFETY: a fully initialised struct.
        unsafe { Shell_NotifyIconW(NIM_ADD, &icon_data(window)) };
        return 0;
    }
    // SAFETY: the default handling of a message of this window.
    unsafe { DefWindowProcW(window, message, w, l) }
}

/// Shows the icon until the user ends the agent (which kills `agent`) or `agent` ends by itself.
pub fn run(agent: &mut Child) -> Result<(), String> {
    let class = wide("mvf-agent-tray");
    // SAFETY: the class and window belong to this thread; the strings outlive the calls.
    let window = unsafe {
        let mut kind: WNDCLASSW = std::mem::zeroed();
        kind.lpfnWndProc = Some(handle);
        kind.hInstance = GetModuleHandleW(std::ptr::null());
        kind.lpszClassName = class.as_ptr();
        RegisterClassW(&kind);
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            kind.hInstance,
            std::ptr::null(),
        )
    };
    if window.is_null() {
        return Err("no window for the notification icon".into());
    }
    // SAFETY: an initialised struct and a window of this thread. A desktop without a taskbar yet
    // (early at logon) sends TaskbarCreated later, and the icon is added then.
    unsafe {
        Shell_NotifyIconW(NIM_ADD, &icon_data(window));
        SetTimer(window, 1, 1000, None);
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            if message.message == WM_TIMER && !matches!(agent.try_wait(), Ok(None)) {
                break;
            }
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        KillTimer(window, 1);
        Shell_NotifyIconW(NIM_DELETE, &icon_data(window));
    }
    Ok(())
}
