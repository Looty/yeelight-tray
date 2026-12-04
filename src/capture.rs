//! GDI screen capture: the primary screen, StretchBlt (COLORONCOLOR, sampled) into a W x H (128x72) 32bpp DIB.
//! All GDI objects are created once and reused; a frame allocates nothing.

use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::color::{H, W};

pub struct Capture {
    screen_dc: HDC,
    mem_dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    bits: *const u32,
}

impl Capture {
    pub fn new() -> Option<Capture> {
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return None;
            }
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: W as i32,
                    biHeight: -(H as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib = match CreateDIBSection(Some(mem_dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(d) if !bits.is_null() => d,
                _ => {
                    let _ = DeleteDC(mem_dc);
                    ReleaseDC(None, screen_dc);
                    return None;
                }
            };
            let old = SelectObject(mem_dc, dib.into());
            SetStretchBltMode(mem_dc, COLORONCOLOR);
            let _ = SetBrushOrgEx(mem_dc, 0, 0, None);
            Some(Capture { screen_dc, mem_dc, dib, old, bits: bits as *const u32 })
        }
    }

    /// False if the screen could not be read (lock screen, UAC desktop...).
    pub fn grab(&mut self) -> bool {
        unsafe {
            let sw = GetSystemMetrics(SM_CXSCREEN);
            let sh = GetSystemMetrics(SM_CYSCREEN);
            if sw <= 0 || sh <= 0 {
                return false;
            }
            if !StretchBlt(self.mem_dc, 0, 0, W as i32, H as i32, Some(self.screen_dc), 0, 0, sw, sh, SRCCOPY).as_bool() {
                return false;
            }
            let _ = GdiFlush();
            true
        }
    }

    /// The last grabbed frame, 0x??RRGGBB per pixel, W*H.
    pub fn pixels(&self) -> &[u32] {
        // SAFETY: the DIB section stays selected and alive for as long as self; it is W*H 32-bit pixels.
        unsafe { std::slice::from_raw_parts(self.bits, W * H) }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old);
            let _ = DeleteDC(self.mem_dc);
            let _ = DeleteObject(self.dib.into());
            ReleaseDC(None, self.screen_dc);
        }
    }
}
