//! Windows adapter: revision-bound snapshots and per-item history/cloud exclusions.
use crate::clipboard::{
    validate_text, ClipboardAdapter, ClipboardError, ClipboardResult, ClipboardSnapshot, MAX_TEXT,
};

#[cfg(windows)]
mod native {
    use super::*;
    use crate::{
        clipboard::{Access, Admission},
        explorer::{self, Staging},
    };
    use std::{
        cell::RefCell,
        ffi::{c_void, OsString},
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::PathBuf,
    };
    use winapi::shared::windef::HWND;
    use winapi::um::winuser::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, TranslateMessage, MSG, PM_REMOVE, WM_DESTROYCLIPBOARD, WM_RENDERFORMAT,
        WNDCLASSW,
    };

    const HDROP: u32 = 15;
    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(drop: *mut c_void, index: u32, path: *mut u16, capacity: u32) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }
    const UNICODE_TEXT: u32 = 13;
    const MOVABLE: u32 = 2;
    const MAX_OS_TEXT: usize = MAX_TEXT * 2 + 2;
    const MAX_WINDOW_MESSAGES: usize = 32;
    const EXCLUSIONS: [&str; 3] = [
        "ExcludeClipboardContentFromMonitorProcessing",
        "CanUploadToCloudClipboard",
        "CanIncludeInClipboardHistory",
    ];
    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn GetClipboardOwner() -> HWND;
        fn OpenClipboard(window: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn SetClipboardData(format: u32, data: *mut c_void) -> *mut c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, size: usize) -> *mut c_void;
        fn GlobalFree(memory: *mut c_void) -> *mut c_void;
        fn GlobalSize(memory: *mut c_void) -> usize;
        fn GlobalLock(memory: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(memory: *mut c_void) -> i32;
    }
    struct Opened;
    impl Drop for Opened {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }
    struct Locked(*mut c_void);
    impl Drop for Locked {
        fn drop(&mut self) {
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }
    struct Memory(*mut c_void);
    impl Drop for Memory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    GlobalFree(self.0);
                }
            }
        }
    }
    struct Window(winapi::shared::windef::HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }
    pub fn revision() -> ClipboardResult<u64> {
        let number = unsafe { GetClipboardSequenceNumber() };
        if number == 0 {
            Err(ClipboardError::Unavailable)
        } else {
            Ok(number.into())
        }
    }
    fn open(window: *mut c_void) -> ClipboardResult<Opened> {
        if unsafe { OpenClipboard(window) } == 0 {
            Err(ClipboardError::Busy)
        } else {
            Ok(Opened)
        }
    }
    fn read_text() -> ClipboardResult<Option<String>> {
        if unsafe { IsClipboardFormatAvailable(UNICODE_TEXT) } == 0 {
            return Ok(None);
        }
        let data = unsafe { GetClipboardData(UNICODE_TEXT) };
        if data.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        let size = unsafe { GlobalSize(data) };
        if size > MAX_OS_TEXT {
            return Err(ClipboardError::TooLarge);
        }
        if size == 0 || !size.is_multiple_of(2) {
            return Err(ClipboardError::Invalid);
        }
        let pointer = unsafe { GlobalLock(data) };
        if pointer.is_null() {
            return Err(ClipboardError::Busy);
        }
        let _locked = Locked(data);
        let units = unsafe { std::slice::from_raw_parts(pointer.cast::<u16>(), size / 2) };
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .ok_or(ClipboardError::Invalid)?;
        let text = String::from_utf16(&units[..end]).map_err(|_| ClipboardError::Invalid)?;
        validate_text(&text)?;
        Ok(Some(text))
    }
    fn memory(bytes: &[u8]) -> ClipboardResult<Memory> {
        let allocation = Memory(unsafe { GlobalAlloc(MOVABLE, bytes.len()) });
        if allocation.0.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        let pointer = unsafe { GlobalLock(allocation.0) };
        if pointer.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        let _locked = Locked(allocation.0);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
        }
        Ok(allocation)
    }
    fn place(format: u32, mut allocation: Memory) -> ClipboardResult<()> {
        if unsafe { SetClipboardData(format, allocation.0) }.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        allocation.0 = std::ptr::null_mut();
        Ok(())
    }
    fn exclusions() -> ClipboardResult<Vec<(u32, Memory)>> {
        EXCLUSIONS
            .iter()
            .map(|name| {
                let format = unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) };
                if format == 0 {
                    return Err(ClipboardError::Unavailable);
                }
                Ok((format, memory(&0u32.to_ne_bytes())?))
            })
            .collect()
    }
    fn file_paths() -> ClipboardResult<Vec<PathBuf>> {
        let drop = unsafe { GetClipboardData(HDROP) };
        if drop.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        let count = unsafe { DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0) };
        if count == 0 || count as usize > explorer::MAX_ENTRIES {
            return Err(ClipboardError::Invalid);
        }
        let mut paths = Vec::new();
        let mut units = 0usize;
        for index in 0..count {
            let len = unsafe { DragQueryFileW(drop, index, std::ptr::null_mut(), 0) };
            units += len as usize;
            if len == 0 || len > 32767 || units > 1024 * 1024 {
                return Err(ClipboardError::Invalid);
            }
            let mut path = vec![0; len as usize + 1];
            if unsafe { DragQueryFileW(drop, index, path.as_mut_ptr(), len + 1) } != len {
                return Err(ClipboardError::Invalid);
            }
            let path = PathBuf::from(OsString::from_wide(&path[..len as usize]));
            if !path.is_absolute()
                || !matches!(path.components().next(),Some(std::path::Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)))
            {
                return Err(ClipboardError::Invalid);
            }
            paths.push(path);
        }
        Ok(paths)
    }

    struct Pending {
        access: Access,
        ticket: Admission,
        id: u128,
        staging: Option<Staging>,
    }
    thread_local! {static OFFER:RefCell<Option<Pending>>=const {RefCell::new(None)};}

    fn render(pending: &mut Pending) -> ClipboardResult<()> {
        let staging =
            explorer::download(&pending.access, &pending.ticket, pending.id).map_err(|error| {
                if error.kind() == std::io::ErrorKind::FileTooLarge {
                    ClipboardError::FilesTooLarge
                } else {
                    ClipboardError::Unavailable
                }
            })?;
        // DROPFILES: offset, POINT, fNC, fWide, then a double-NUL terminated UTF-16 list.
        let mut bytes = vec![0u8; 20];
        bytes[0] = 20;
        bytes[16] = 1;
        for path in &staging.roots {
            bytes.extend(
                path.as_os_str()
                    .encode_wide()
                    .chain(Some(0))
                    .flat_map(u16::to_le_bytes),
            );
        }
        bytes.extend([0, 0]);
        let data = memory(&bytes)?;
        if !pending.access.is_current(&pending.ticket) || !pending.access.is_enabled() {
            return Err(ClipboardError::Cancelled);
        }
        // The requesting process has the clipboard open during WM_RENDERFORMAT.
        place(HDROP, data)?;
        pending.staging = Some(staging);
        Ok(())
    }

    unsafe extern "system" fn clipboard_proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
        match msg {
            WM_RENDERFORMAT if w == HDROP as usize => {
                OFFER.with(|slot| {
                    let Some(mut pending) = slot.take() else {
                        return;
                    };
                    if let Err(error) = render(&mut pending) {
                        pending.access.report(error.notice());
                    } else {
                        slot.replace(Some(pending));
                    }
                });
                0
            }
            WM_DESTROYCLIPBOARD => {
                OFFER.with(|slot| drop(slot.take()));
                0
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }

    fn create_window() -> ClipboardResult<Window> {
        let class = wide("M2ClipboardOwner");
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) }.cast();
        static REGISTERED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*REGISTERED.get_or_init(|| unsafe {
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(clipboard_proc);
            wc.hInstance = instance;
            wc.lpszClassName = class.as_ptr();
            RegisterClassW(&wc) != 0
        }) {
            return Err(ClipboardError::Unavailable);
        }
        let handle = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                (-3isize) as _,
                std::ptr::null_mut(),
                instance,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() {
            Err(ClipboardError::Unavailable)
        } else {
            Ok(Window(handle))
        }
    }
    #[derive(Default)]
    pub struct Desktop {
        window: Option<Window>,
    }
    impl Desktop {
        fn replace(&mut self) -> ClipboardResult<Opened> {
            let metadata = exclusions()?;
            if self.window.is_none() {
                self.window = Some(create_window()?);
            }
            let opened = open(self.window.as_ref().unwrap().0.cast())?;
            if unsafe { EmptyClipboard() } == 0 {
                return Err(ClipboardError::Busy);
            }
            for (format, value) in metadata {
                place(format, value)?;
            }
            Ok(opened)
        }
    }
    impl ClipboardAdapter for Desktop {
        fn revision(&mut self) -> ClipboardResult<u64> {
            revision()
        }
        fn read(&mut self) -> ClipboardResult<ClipboardSnapshot> {
            let _opened = open(std::ptr::null_mut())?;
            let has_files = unsafe { IsClipboardFormatAvailable(HDROP) } != 0;
            let own = self
                .window
                .as_ref()
                .is_some_and(|window| window.0 == unsafe { GetClipboardOwner() });
            let files = if has_files && !own {
                file_paths()?
            } else {
                vec![]
            };
            let text = if has_files { None } else { read_text()? };
            Ok(ClipboardSnapshot {
                revision: revision()?,
                text,
                files,
            })
        }
        fn received_files(&self) -> Option<u128> {
            if !self
                .window
                .as_ref()
                .is_some_and(|window| window.0 == unsafe { GetClipboardOwner() })
            {
                return None;
            }
            OFFER.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .filter(|p| p.access.is_current(&p.ticket))
                    .map(|p| p.id)
            })
        }
        fn write_files(
            &mut self,
            access: Access,
            ticket: Admission,
            id: u128,
        ) -> ClipboardResult<u64> {
            if !access.files().lock().unwrap().ready() {
                return Err(ClipboardError::Unavailable);
            }
            let _opened = self.replace()?;
            OFFER.with(|slot| {
                slot.replace(Some(Pending {
                    access,
                    ticket,
                    id,
                    staging: None,
                }))
            });
            unsafe {
                SetClipboardData(HDROP, std::ptr::null_mut());
            }
            if unsafe { IsClipboardFormatAvailable(HDROP) } == 0 {
                OFFER.with(|slot| drop(slot.take()));
                return Err(ClipboardError::Unavailable);
            }
            revision()
        }
        fn write(&mut self, text: &str) -> ClipboardResult<u64> {
            validate_text(text)?;
            let bytes: Vec<u8> = wide(text)
                .iter()
                .flat_map(|unit| unit.to_ne_bytes())
                .collect();
            let payload = memory(&bytes)?;
            let _opened = self.replace()?;
            place(UNICODE_TEXT, payload)?;
            revision()
        }
        fn idle(&mut self) {
            for _ in 0..MAX_WINDOW_MESSAGES {
                let mut message: MSG = unsafe { std::mem::zeroed() };
                if unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) } == 0
                {
                    break;
                }
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}
#[cfg(windows)]
pub use native::{revision as sequence, Desktop};
#[cfg(not(windows))]
#[derive(Default)]
pub struct Desktop;
#[cfg(not(windows))]
impl ClipboardAdapter for Desktop {
    fn revision(&mut self) -> ClipboardResult<u64> {
        Err(ClipboardError::Unavailable)
    }
    fn read(&mut self) -> ClipboardResult<ClipboardSnapshot> {
        Err(ClipboardError::Unavailable)
    }
    fn write(&mut self, _: &str) -> ClipboardResult<u64> {
        Err(ClipboardError::Unavailable)
    }
}
