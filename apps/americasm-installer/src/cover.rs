//! Draw the same indexed cover as the in-game browser without a decoder, I/O or a bitmap handle.
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HDC, RGBQUAD, SRCCOPY, StretchDIBits,
};
use windows_sys::Win32::Graphics::Gdi::{
    HALFTONE, RestoreDC, SaveDC, SetBrushOrgEx, SetStretchBltMode,
};

const WIDTH: i32 = 880;
const HEIGHT: i32 = 400;
const AREA: usize = (WIDTH * HEIGHT) as usize;
const IMAGE: &[u8; AREA + 1024] = include_bytes!("../../../assets/causeway.pal8");

/// BITMAPINFO uses a variable-length color table directly after the header.
#[repr(C)]
struct IndexedBitmap {
    header: BITMAPINFOHEADER,
    palette: [RGBQUAD; 256],
}

fn bitmap() -> &'static IndexedBitmap {
    static INFO: OnceLock<IndexedBitmap> = OnceLock::new();
    INFO.get_or_init(|| IndexedBitmap {
        header: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: WIDTH,
            biHeight: -HEIGHT,
            biPlanes: 1,
            biBitCount: 8,
            biCompression: BI_RGB,
            biSizeImage: AREA as u32,
            biClrUsed: 256,
            ..Default::default()
        },
        palette: std::array::from_fn(|i| {
            let at = AREA + i * 4;
            RGBQUAD {
                rgbBlue: IMAGE[at],
                rgbGreen: IMAGE[at + 1],
                rgbRed: IMAGE[at + 2],
                rgbReserved: 0,
            }
        }),
    })
}

/// The caller owns a valid GDI device context. An unavailable cover leaves the solid surface intact.
pub(super) unsafe fn draw(dc: HDC, rect: RECT) -> bool {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 {
        return false;
    }
    let sw = (w * HEIGHT / h).clamp(1, WIDTH);
    let sh = (h * WIDTH / w).clamp(1, HEIGHT);
    // Default BLACKONWHITE combines neighbouring colors with a bitwise AND.
    // Scope the halftone mode and brush origin to this drawing operation.
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 {
        return false;
    }
    let scaled = unsafe {
        SetStretchBltMode(dc, HALFTONE) != 0 && SetBrushOrgEx(dc, 0, 0, std::ptr::null_mut()) != 0
    };
    // SAFETY: WIDTH is DWORD aligned, IMAGE contains all 400 rows, and IndexedBitmap
    // has the exact C layout of an 8bpp BITMAPINFO with its full 256-entry RGB table.
    let copied = scaled
        && unsafe {
            StretchDIBits(
                dc,
                rect.left,
                rect.top,
                w,
                h,
                (WIDTH - sw) * 2 / 3,
                (HEIGHT - sh) / 2,
                sw,
                sh,
                IMAGE.as_ptr().cast(),
                std::ptr::from_ref(bitmap()).cast::<BITMAPINFO>(),
                DIB_RGB_COLORS,
                SRCCOPY,
            ) != 0
        };
    let restored = unsafe { RestoreDC(dc, saved) != 0 };
    copied && restored
}
