//! Minimal Win32 shell used only by the ANGLE experiment (not the app runner).
#![cfg(windows)]
use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::ptr;
type Ptr = *mut c_void;
type Proc = unsafe extern "system" fn(Ptr, u32, usize, isize) -> isize;
#[repr(C)]
struct Class {
    style: u32,
    proc: Proc,
    extra: i32,
    window_extra: i32,
    instance: Ptr,
    icon: Ptr,
    cursor: Ptr,
    brush: Ptr,
    menu: *const u16,
    name: *const u16,
}
#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}
#[repr(C)]
#[derive(Default)]
struct Message {
    hwnd: Ptr,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: Point,
    private: u32,
}
#[repr(C)]
#[derive(Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}
#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(class: *const Class) -> u16;
    fn DefWindowProcW(hwnd: Ptr, message: u32, wparam: usize, lparam: isize) -> isize;
    fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: Ptr,
        menu: Ptr,
        instance: Ptr,
        param: Ptr,
    ) -> Ptr;
    fn PeekMessageW(message: *mut Message, hwnd: Ptr, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(message: *const Message) -> i32;
    fn DispatchMessageW(message: *const Message) -> isize;
    fn PostQuitMessage(code: i32);
    fn DestroyWindow(hwnd: Ptr) -> i32;
    fn GetClientRect(hwnd: Ptr, rect: *mut Rect) -> i32;
    fn GetAsyncKeyState(key: i32) -> i16;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Ptr;
}
unsafe extern "system" fn proc(hwnd: Ptr, message: u32, wparam: usize, lparam: isize) -> isize {
    if message == 0x10 {
        unsafe {
            PostQuitMessage(0);
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
pub struct Window {
    pub hwnd: Ptr,
}
impl Window {
    pub unsafe fn new() -> Self {
        unsafe {
            let name: Vec<u16> = OsStr::new("SimpleDouyinAngleProbe")
                .encode_wide()
                .chain(Some(0))
                .collect();
            let instance = GetModuleHandleW(ptr::null());
            let class = Class {
                style: 0x20,
                proc,
                extra: 0,
                window_extra: 0,
                instance,
                icon: ptr::null_mut(),
                cursor: ptr::null_mut(),
                brush: ptr::null_mut(),
                menu: ptr::null(),
                name: name.as_ptr(),
            };
            assert_ne!(RegisterClassW(&class), 0);
            let hwnd = CreateWindowExW(
                0,
                name.as_ptr(),
                name.as_ptr(),
                0x10CF0000,
                120,
                120,
                976,
                579,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null_mut(),
            );
            assert!(!hwnd.is_null());
            Self { hwnd }
        }
    }
    pub unsafe fn pump(&self) -> bool {
        unsafe {
            let mut msg = Message::default();
            while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, 1) != 0 {
                if msg.message == 0x12 {
                    return false;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            GetAsyncKeyState(27) >= 0
        }
    }
    pub unsafe fn size(&self) -> (i32, i32) {
        unsafe {
            let mut rect = Rect::default();
            GetClientRect(self.hwnd, &mut rect);
            (rect.right.max(1), rect.bottom.max(1))
        }
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}
