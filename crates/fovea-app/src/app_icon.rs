//! Programmatic "Focal Check" (Plan A) icon renderer, multi-resolution `.ico` encoder, and
//! Win32 32-bit alpha `HICON` lifecycle management for Fovea.
//!
//! Renders two scale-tuned variants using 8×8 supersampled analytic SDF geometry:
//! - **Large (`size >= 40`)**: `128×128` design grid with the rounded-square indigo-violet
//!   gradient base, top-left radial soft glow, inner highlight stroke, outer retinal focus ring,
//!   clockwise dynamic focus arc, and crisp white focus checkmark.
//! - **Small (`size < 40`)**: `32×32` high-sharpness design grid simplified for `16/20/24/32 px`
//!   tray icons, notifications, and window title bars with thickened strokes for crisp legibility.

use std::f32::consts::{FRAC_PI_2, TAU};

/// Standard multi-resolution icon sizes embedded into `assets/icon.ico` and `fovea.exe`.
pub const ICO_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// Sizes strictly below this threshold render the high-sharpness `32×32` small variant.
pub const LARGE_VARIANT_MIN_SIZE: u32 = 40;

const MIN_ICON_SIZE: u32 = 8;
const MAX_ICON_SIZE: u32 = 512;
const SUPERSAMPLE_GRID: u32 = 8;

/// Primary diagonal gradient color stops (`#7C6CFF` -> `#5850EC` -> `#312E81`).
const GRAD_START: [f32; 3] = [124.0, 108.0, 255.0];
const GRAD_MID: [f32; 3] = [88.0, 80.0, 236.0];
const GRAD_END: [f32; 3] = [49.0, 46.0, 129.0];
const GRAD_MID_STOP: f32 = 0.52;

/// Top-left radial soft glow (`#C4B5FD`, peak alpha `0.45`).
const GLOW_COLOR: [f32; 3] = [196.0, 181.0, 253.0];
const GLOW_PEAK_ALPHA: f32 = 0.45;
const GLOW_CX: f32 = 0.32;
const GLOW_CY: f32 = 0.22;
const GLOW_RADIUS: f32 = 0.70;

const WHITE: [f32; 3] = [255.0, 255.0, 255.0];
const ARC_TINT: [f32; 3] = [224.0, 231.0, 255.0]; // `#E0E7FF`

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        lerp(a[0], b[0], t),
        lerp(a[1], b[1], t),
        lerp(a[2], b[2], t),
    ]
}

#[inline]
fn blend_over_opaque(dst: [f32; 3], src: [f32; 3], src_alpha: f32) -> [f32; 3] {
    let inv = 1.0 - src_alpha;
    [
        dst[0] * inv + src[0] * src_alpha,
        dst[1] * inv + src[1] * src_alpha,
        dst[2] * inv + src[2] * src_alpha,
    ]
}

/// Exact signed distance to an axis-aligned rounded rectangle centered at `(cx, cy)` with
/// half-extents `(hx, hy)` and corner radius `r`. Negative values are inside.
#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let out_x = qx.max(0.0);
    let out_y = qy.max(0.0);
    let outside = (out_x * out_x + out_y * out_y).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

/// Exact Euclidean distance from point `(px, py)` to line segment `(ax, ay) -> (bx, by)`.
#[inline]
fn segment_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq > 0.0 {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = wx - vx * t;
    let dy = wy - vy * t;
    (dx * dx + dy * dy).sqrt()
}

/// Evaluates the shared rounded-square base fill (diagonal gradient + top-left radial soft glow)
/// for normalized bounding-box coordinates `(u, v)` in `[0, 1] × [0, 1]`.
#[inline]
fn eval_base_fill(u: f32, v: f32) -> [f32; 3] {
    let t = ((u + v) * 0.5).clamp(0.0, 1.0);
    let grad = if t <= GRAD_MID_STOP {
        lerp_rgb(GRAD_START, GRAD_MID, t / GRAD_MID_STOP)
    } else {
        lerp_rgb(
            GRAD_MID,
            GRAD_END,
            (t - GRAD_MID_STOP) / (1.0 - GRAD_MID_STOP),
        )
    };
    let gx = u - GLOW_CX;
    let gy = v - GLOW_CY;
    let glow_d = ((gx * gx + gy * gy).sqrt() / GLOW_RADIUS).clamp(0.0, 1.0);
    let glow_alpha = GLOW_PEAK_ALPHA * (1.0 - glow_d);
    if glow_alpha > 0.0 {
        blend_over_opaque(grad, GLOW_COLOR, glow_alpha)
    } else {
        grad
    }
}

/// Evaluates one subpixel sample in the `128×128` large-variant coordinate space.
#[inline]
fn sample_large_variant(px: f32, py: f32, arc_sweep: f32, arc_end: (f32, f32)) -> Option<[f32; 3]> {
    // Rounded-square base: x=6, y=6, w=116, h=116, rx=28.
    let base_sdf = rounded_rect_sdf(px, py, 64.0, 64.0, 58.0, 58.0, 28.0);
    if base_sdf > 0.0 {
        return None;
    }

    let u = (px - 6.0) / 116.0;
    let v = (py - 6.0) / 116.0;
    let mut color = eval_base_fill(u, v);

    // Inner highlight border: x=7, y=7, w=114, h=114, rx=27, stroke=#FFFFFF (a=0.22), width=2.
    let border_sdf = rounded_rect_sdf(px, py, 64.0, 64.0, 57.0, 57.0, 27.0);
    if border_sdf.abs() <= 1.0 {
        color = blend_over_opaque(color, WHITE, 0.22);
    }

    let dx = px - 64.0;
    let dy = py - 64.0;
    let dist_center = (dx * dx + dy * dy).sqrt();

    // Outer retinal focus ring: center (64, 64), r=41, stroke=#FFFFFF (a=0.24), width=5.
    if (dist_center - 41.0).abs() <= 2.5 {
        color = blend_over_opaque(color, WHITE, 0.24);
    }

    // Middle dynamic focus arc: center (64, 64), r=30, from -90 deg (64, 34) clockwise ~246 deg
    // to (36.5, 76), round caps, stroke=#E0E7FF (a=0.68), width=6.
    const ARC_RADIUS: f32 = 30.0;
    const ARC_HALF_W: f32 = 3.0;
    if (dist_center - ARC_RADIUS).abs() <= ARC_HALF_W + 0.5 {
        let theta = dy.atan2(dx);
        let rel = (theta - (-FRAC_PI_2)).rem_euclid(TAU);
        let arc_dist = if rel <= arc_sweep {
            (dist_center - ARC_RADIUS).abs()
        } else {
            let dsx = px - 64.0;
            let dsy = py - 34.0;
            let dex = px - arc_end.0;
            let dey = py - arc_end.1;
            (dsx * dsx + dsy * dsy).min(dex * dex + dey * dey).sqrt()
        };
        if arc_dist <= ARC_HALF_W {
            color = blend_over_opaque(color, ARC_TINT, 0.68);
        }
    }

    // Core pure-white focus checkmark: (46, 65.5) -> (58.5, 78) -> (85, 49.5), width=10.5.
    let d1 = segment_dist(px, py, 46.0, 65.5, 58.5, 78.0);
    let d2 = segment_dist(px, py, 58.5, 78.0, 85.0, 49.5);
    if d1.min(d2) <= 5.25 {
        color = WHITE;
    }

    Some(color)
}

/// Evaluates one subpixel sample in the `32×32` small-variant coordinate space (`size < 40`).
#[inline]
fn sample_small_variant(px: f32, py: f32) -> Option<[f32; 3]> {
    // Rounded-square base: x=1.5, y=1.5, w=29, h=29, rx=7.5.
    let base_sdf = rounded_rect_sdf(px, py, 16.0, 16.0, 14.5, 14.5, 7.5);
    if base_sdf > 0.0 {
        return None;
    }

    let u = (px - 1.5) / 29.0;
    let v = (py - 1.5) / 29.0;
    let mut color = eval_base_fill(u, v);

    // Focus ring: center (16, 16), r=10.2, stroke=#E0E7FF (a=0.45), width=2.0.
    let dx = px - 16.0;
    let dy = py - 16.0;
    let dist_center = (dx * dx + dy * dy).sqrt();
    if (dist_center - 10.2).abs() <= 1.0 {
        color = blend_over_opaque(color, ARC_TINT, 0.45);
    }

    // Bold pure-white checkmark: (10.5, 16.5) -> (14.3, 20.3) -> (22.0, 11.8), width=3.2.
    let d1 = segment_dist(px, py, 10.5, 16.5, 14.3, 20.3);
    let d2 = segment_dist(px, py, 14.3, 20.3, 22.0, 11.8);
    if d1.min(d2) <= 1.6 {
        color = WHITE;
    }

    Some(color)
}

fn render_fovea_icon(size: u32, bgra: bool) -> Vec<u8> {
    let clamped = size.clamp(MIN_ICON_SIZE, MAX_ICON_SIZE);
    let side = clamped as usize;
    let mut out = vec![0u8; side * side * 4];
    let use_large = clamped >= LARGE_VARIANT_MIN_SIZE;
    let design_extent = if use_large { 128.0_f32 } else { 32.0_f32 };
    let scale = design_extent / clamped as f32;
    let sub_inv = 1.0_f32 / SUPERSAMPLE_GRID as f32;
    let total_samples = (SUPERSAMPLE_GRID * SUPERSAMPLE_GRID) as f32;

    // Exact clockwise sweep from top (-90 deg) to bottom-left (36.5, 76) on r=30 around (64, 64).
    let end_angle = (76.0_f32 - 64.0_f32).atan2(36.5_f32 - 64.0_f32);
    let arc_sweep = (end_angle - (-FRAC_PI_2)).rem_euclid(TAU);
    let arc_end = (64.0 + 30.0 * end_angle.cos(), 64.0 + 30.0 * end_angle.sin());

    for y in 0..side {
        for x in 0..side {
            let mut sum_r = 0.0_f32;
            let mut sum_g = 0.0_f32;
            let mut sum_b = 0.0_f32;
            let mut inside = 0u32;

            for sy in 0..SUPERSAMPLE_GRID {
                let py = (y as f32 + (sy as f32 + 0.5) * sub_inv) * scale;
                for sx in 0..SUPERSAMPLE_GRID {
                    let px = (x as f32 + (sx as f32 + 0.5) * sub_inv) * scale;
                    let sample = if use_large {
                        sample_large_variant(px, py, arc_sweep, arc_end)
                    } else {
                        sample_small_variant(px, py)
                    };
                    if let Some(rgb) = sample {
                        sum_r += rgb[0];
                        sum_g += rgb[1];
                        sum_b += rgb[2];
                        inside += 1;
                    }
                }
            }

            if inside == 0 {
                continue;
            }

            let inv_inside = 1.0_f32 / inside as f32;
            let r = (sum_r * inv_inside).round().clamp(0.0, 255.0) as u8;
            let g = (sum_g * inv_inside).round().clamp(0.0, 255.0) as u8;
            let b = (sum_b * inv_inside).round().clamp(0.0, 255.0) as u8;
            let a = ((inside as f32 / total_samples) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;

            let offset = (y * side + x) * 4;
            if bgra {
                out[offset] = b;
                out[offset + 1] = g;
                out[offset + 2] = r;
                out[offset + 3] = a;
            } else {
                out[offset] = r;
                out[offset + 1] = g;
                out[offset + 2] = b;
                out[offset + 3] = a;
            }
        }
    }

    out
}

/// Renders the Fovea "Focal Check" icon at `size × size` as top-down straight-alpha RGBA bytes.
///
/// Sizes `< 40` use the simplified high-contrast `32×32` small variant; sizes `>= 40` use the
/// full `128×128` three-layer focus-ring variant. `size` is clamped to `8..=512`.
pub fn render_fovea_icon_rgba(size: u32) -> Vec<u8> {
    render_fovea_icon(size, false)
}

/// Renders the Fovea "Focal Check" icon at `size × size` as top-down straight-alpha BGRA bytes.
///
/// Uses the same 8×8 supersampled geometry and `< 40` / `>= 40` variant split as
/// [`render_fovea_icon_rgba`], in the byte order expected by Win32 DIBs and `.ico` resources.
pub fn render_fovea_icon_bgra(size: u32) -> Vec<u8> {
    render_fovea_icon(size, true)
}

/// Packs top-down `size × size` straight-alpha BGRA pixels into a standard Win32 32-bit DIB icon
/// image frame (`BITMAPINFOHEADER` with `biHeight = size * 2` + bottom-up XOR BGRA rows +
/// 4-byte-aligned bottom-up 1-bit AND transparency mask).
///
/// Returns `None` if `size == 0` or `bgra.len() != size * size * 4`.
pub fn encode_ico_dib_frame(size: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let side = size as usize;
    if side == 0 || bgra.len() != side.checked_mul(side)?.checked_mul(4)? {
        return None;
    }
    let row_bytes = side * 4;
    let mask_stride = side.div_ceil(32) * 4;
    let image_bytes = bgra.len().checked_add(mask_stride.checked_mul(side)?)?;

    let mut out = Vec::with_capacity(40 + image_bytes);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&i32::try_from(size).ok()?.to_le_bytes()); // biWidth
    out.extend_from_slice(&i32::try_from(size.checked_mul(2)?).ok()?.to_le_bytes()); // biHeight
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&u32::try_from(image_bytes).ok()?.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&[0u8; 16]); // biXPelsPerMeter, biYPelsPerMeter, biClrUsed, biClrImportant

    // Bottom-up 32-bit BGRA XOR bitmap.
    for row in bgra.chunks_exact(row_bytes).rev() {
        out.extend_from_slice(row);
    }

    // Bottom-up 1-bit AND mask, 4-byte row-aligned (bit=1 where fully transparent).
    for row in bgra.chunks_exact(row_bytes).rev() {
        let mut bits = vec![0u8; mask_stride];
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] == 0 {
                bits[x / 8] |= 0x80 >> (x % 8);
            }
        }
        out.extend_from_slice(&bits);
    }

    Some(out)
}

/// Builds a complete multi-resolution Windows `.ico` file containing 32-bit BGRA DIB frames for
/// each requested size in `sizes`.
pub fn build_fovea_ico_bytes(sizes: &[u32]) -> Vec<u8> {
    let mut frames: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &size in sizes {
        let bgra = render_fovea_icon_bgra(size);
        let clamped = size.clamp(MIN_ICON_SIZE, MAX_ICON_SIZE);
        let dib = encode_ico_dib_frame(clamped, &bgra)
            .expect("rendered BGRA icon buffer must match clamped dimensions");
        frames.push((clamped, dib));
    }

    let count = u16::try_from(frames.len()).expect("ICO frame count fits in u16");
    let header_len = 6 + frames.len() * 16;
    let total_len: usize = header_len + frames.iter().map(|(_, f)| f.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total_len);

    // ICONDIR (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    out.extend_from_slice(&1u16.to_le_bytes()); // idType = ICO
    out.extend_from_slice(&count.to_le_bytes()); // idCount

    // ICONDIRENTRY (16 bytes each)
    let mut offset = u32::try_from(header_len).expect("ICO header offset fits in u32");
    for (size, dib) in &frames {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        let byte_len = u32::try_from(dib.len()).expect("ICO frame length fits in u32");
        out.push(dim); // bWidth
        out.push(dim); // bHeight
        out.push(0); // bColorCount (0 for >= 8bpp)
        out.push(0); // bReserved
        out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&byte_len.to_le_bytes()); // dwBytesInRes
        out.extend_from_slice(&offset.to_le_bytes()); // dwImageOffset
        offset = offset
            .checked_add(byte_len)
            .expect("ICO total size fits in u32");
    }

    for (_, dib) in frames {
        out.extend_from_slice(&dib);
    }

    out
}

/// Builds the repository standard 7-resolution `assets/icon.ico` byte stream
/// (`16, 24, 32, 48, 64, 128, 256 px`).
pub fn build_default_fovea_ico_bytes() -> Vec<u8> {
    build_fovea_ico_bytes(&ICO_SIZES)
}

/// Manages runtime `WM_SETICON` attachment and RAII `HICON` ownership for Fovea's main window.
///
/// Opt-in via [`Self::enable`] from [`crate::run`] so headless `Offscreen` tests never search for
/// or mutate native windows. Once applied to the main window `HWND`, subsequent frames take a
/// single O(1) check with zero syscalls or GDI allocations.
#[derive(Default)]
pub(crate) struct MainWindowIconState {
    #[cfg(windows)]
    inner: win32::WindowIconHost,
}

impl MainWindowIconState {
    /// Arms runtime main-window icon attachment for the desktop shell.
    pub(crate) fn enable(&mut self) {
        #[cfg(windows)]
        self.inner.enable();
    }

    /// Ensures the main window's `ICON_SMALL` and `ICON_BIG` handles have been applied.
    pub(crate) fn ensure_applied(&mut self) {
        #[cfg(windows)]
        self.inner.ensure_applied();
    }
}

#[cfg(windows)]
pub(crate) use win32::{OwnedHicon, create_fovea_small_hicon};

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::null_mut;

    use super::{MAX_ICON_SIZE, MIN_ICON_SIZE, render_fovea_icon_bgra};

    type Bool = i32;
    type Dword = u32;
    type Uint = u32;
    type Handle = *mut c_void;
    type Hwnd = Handle;
    type Hdc = Handle;
    type Hbitmap = Handle;
    type Hicon = Handle;
    type Wparam = usize;
    type Lparam = isize;
    type Lresult = isize;

    const BI_RGB: Dword = 0;
    const DIB_RGB_COLORS: Uint = 0;
    const SM_CXICON: i32 = 11;
    const SM_CXSMICON: i32 = 49;
    const WM_SETICON: Uint = 0x0080;
    const ICON_SMALL: Wparam = 0;
    const ICON_BIG: Wparam = 1;

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: Dword,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: Dword,
        bi_size_image: Dword,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: Dword,
        bi_clr_important: Dword,
    }

    #[repr(C)]
    struct BitmapInfo {
        bmi_header: BitmapInfoHeader,
        bmi_colors: [Dword; 1],
    }

    #[repr(C)]
    struct IconInfo {
        f_icon: Bool,
        x_hotspot: Dword,
        y_hotspot: Dword,
        hbm_mask: Hbitmap,
        hbm_color: Hbitmap,
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateDIBSection(
            hdc: Hdc,
            pbmi: *const BitmapInfo,
            usage: Uint,
            ppv_bits: *mut *mut c_void,
            h_section: Handle,
            offset: Dword,
        ) -> Hbitmap;
        fn CreateBitmap(
            n_width: i32,
            n_height: i32,
            n_planes: Uint,
            n_bit_count: Uint,
            lp_bits: *const c_void,
        ) -> Hbitmap;
        fn DeleteObject(ho: Handle) -> Bool;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateIconIndirect(piconinfo: *const IconInfo) -> Hicon;
        fn DestroyIcon(h_icon: Hicon) -> Bool;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn SendMessageW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
    }

    /// RAII owner of a Win32 `HICON` created by [`CreateIconIndirect`]; calls `DestroyIcon` on
    /// drop.
    pub(crate) struct OwnedHicon {
        handle: Hicon,
    }

    // SAFETY: Win32 `HICON` handles are process-wide USER objects with no thread affinity for
    // reads or `DestroyIcon`.
    unsafe impl Send for OwnedHicon {}

    impl OwnedHicon {
        /// Returns the raw `HICON` handle without transferring ownership.
        pub(crate) fn raw(&self) -> Hicon {
            self.handle
        }

        /// Consumes the wrapper and returns the raw `HICON` handle; caller becomes responsible for
        /// calling `DestroyIcon`.
        pub(crate) fn into_raw(self) -> Hicon {
            let handle = self.handle;
            std::mem::forget(self);
            handle
        }
    }

    impl Drop for OwnedHicon {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` was created by `CreateIconIndirect` and is destroyed once.
                unsafe {
                    let _ = DestroyIcon(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }

    /// System small-icon pixel width (`SM_CXSMICON`, e.g. 16 px at 100%, 24 px at 150%).
    pub(crate) fn small_icon_size() -> u32 {
        // SAFETY: Plain metric query with no preconditions.
        let metric = unsafe { GetSystemMetrics(SM_CXSMICON) };
        u32::try_from(metric)
            .ok()
            .filter(|&v| v > 0)
            .unwrap_or(16)
            .clamp(MIN_ICON_SIZE, MAX_ICON_SIZE)
    }

    /// System large-icon pixel width (`SM_CXICON`, e.g. 32 px at 100%, 48 px at 150%).
    pub(crate) fn big_icon_size() -> u32 {
        // SAFETY: Plain metric query with no preconditions.
        let metric = unsafe { GetSystemMetrics(SM_CXICON) };
        u32::try_from(metric)
            .ok()
            .filter(|&v| v > 0)
            .unwrap_or(32)
            .clamp(MIN_ICON_SIZE, MAX_ICON_SIZE)
    }

    /// Creates a 32-bit alpha Win32 `HICON` from top-down straight-alpha BGRA pixels via
    /// `CreateDIBSection` + `CreateBitmap` monochrome mask + `CreateIconIndirect`.
    pub(crate) fn create_hicon_from_bgra(size: u32, bgra: &[u8]) -> Option<OwnedHicon> {
        let side = size as usize;
        if side == 0 || bgra.len() != side.checked_mul(side)?.checked_mul(4)? {
            return None;
        }
        let dim = i32::try_from(size).ok()?;

        let bmi = BitmapInfo {
            bmi_header: BitmapInfoHeader {
                bi_size: size_of::<BitmapInfoHeader>() as Dword,
                bi_width: dim,
                // Negative height defines a top-down DIB matching `bgra`'s row order.
                bi_height: -dim,
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: BI_RGB,
                bi_size_image: u32::try_from(bgra.len()).ok()?,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            bmi_colors: [0],
        };

        let mut bits: *mut c_void = null_mut();
        // SAFETY: `bmi` is fully initialized with `bi_size == size_of::<BitmapInfoHeader>()`,
        // `bits` receives the DIB pixel buffer allocated by GDI, and `hbm_color` is deleted below.
        let hbm_color =
            unsafe { CreateDIBSection(null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if hbm_color.is_null() || bits.is_null() {
            if !hbm_color.is_null() {
                // SAFETY: `hbm_color` was just created by `CreateDIBSection`.
                unsafe {
                    let _ = DeleteObject(hbm_color);
                }
            }
            return None;
        }

        // SAFETY: `CreateDIBSection` allocated exactly `size * size * 4` bytes at `bits`, non-
        // overlapping with `bgra`.
        unsafe {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
        }

        // `CreateBitmap` requires top-down 1-bit monochrome scan lines aligned to 16-bit WORDs.
        let word_stride = side.div_ceil(16) * 2;
        let mut mask = vec![0u8; word_stride * side];
        for (y, row) in bgra.chunks_exact(side * 4).enumerate() {
            let mask_row = &mut mask[y * word_stride..(y + 1) * word_stride];
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                if pixel[3] == 0 {
                    mask_row[x / 8] |= 0x80 >> (x % 8);
                }
            }
        }

        // SAFETY: `mask` contains `side` WORD-aligned 1-bit scan lines for `dim × dim`.
        let hbm_mask = unsafe { CreateBitmap(dim, dim, 1, 1, mask.as_ptr().cast()) };
        if hbm_mask.is_null() {
            // SAFETY: `hbm_color` is owned locally and has not been deleted.
            unsafe {
                let _ = DeleteObject(hbm_color);
            }
            return None;
        }

        let icon_info = IconInfo {
            f_icon: 1,
            x_hotspot: 0,
            y_hotspot: 0,
            hbm_mask,
            hbm_color,
        };
        // SAFETY: `icon_info` holds two valid bitmaps of matching dimensions. `CreateIconIndirect`
        // duplicates both bitmaps internally, so we delete our local GDI handles immediately after.
        let hicon = unsafe { CreateIconIndirect(&icon_info) };
        // SAFETY: Both bitmaps are owned locally and no longer needed after `CreateIconIndirect`.
        unsafe {
            let _ = DeleteObject(hbm_mask);
            let _ = DeleteObject(hbm_color);
        }

        if hicon.is_null() {
            None
        } else {
            Some(OwnedHicon { handle: hicon })
        }
    }

    /// Creates a 32-bit alpha Fovea `HICON` at the requested pixel dimension.
    pub(crate) fn create_fovea_hicon(size: u32) -> Option<OwnedHicon> {
        let clamped = size.clamp(MIN_ICON_SIZE, MAX_ICON_SIZE);
        let bgra = render_fovea_icon_bgra(clamped);
        create_hicon_from_bgra(clamped, &bgra)
    }

    /// Creates a 32-bit alpha Fovea `HICON` sized to the current system `SM_CXSMICON`.
    pub(crate) fn create_fovea_small_hicon() -> Option<OwnedHicon> {
        create_fovea_hicon(small_icon_size())
    }

    /// Creates a 32-bit alpha Fovea `HICON` sized to the current system `SM_CXICON`.
    pub(crate) fn create_fovea_big_hicon() -> Option<OwnedHicon> {
        create_fovea_hicon(big_icon_size())
    }

    /// Owns the runtime `ICON_SMALL` and `ICON_BIG` handles applied to Fovea's main window so they
    /// remain valid for the window's entire lifetime and are destroyed once on shutdown.
    #[derive(Default)]
    pub(crate) struct WindowIconHost {
        enabled: bool,
        applied_hwnd: usize,
        small: Option<OwnedHicon>,
        big: Option<OwnedHicon>,
    }

    impl WindowIconHost {
        pub(crate) fn enable(&mut self) {
            self.enabled = true;
        }

        pub(crate) fn ensure_applied(&mut self) {
            if !self.enabled || self.applied_hwnd != 0 {
                return;
            }
            let Some(hwnd) = crate::tray::find_main_window_hwnd() else {
                return;
            };
            let _ = self.apply_to_hwnd(hwnd);
        }

        pub(crate) fn apply_to_hwnd(&mut self, hwnd: Hwnd) -> bool {
            if hwnd.is_null() {
                return false;
            }
            if self.applied_hwnd == hwnd.addr() {
                return true;
            }
            if self.small.is_none() {
                self.small = create_fovea_small_hicon();
            }
            if self.big.is_none() {
                self.big = create_fovea_big_hicon();
            }
            let mut applied_any = false;
            if let Some(small) = &self.small {
                // SAFETY: `hwnd` is a live window of this process and `small` remains owned by
                // `self` until after the window closes.
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small.raw() as Lparam);
                }
                applied_any = true;
            }
            if let Some(big) = &self.big {
                // SAFETY: `hwnd` is a live window of this process and `big` remains owned by `self`
                // until after the window closes.
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG, big.raw() as Lparam);
                }
                applied_any = true;
            }
            if applied_any {
                self.applied_hwnd = hwnd.addr();
            }
            applied_any
        }
    }

    #[cfg(test)]
    mod tests {
        use std::ffi::c_void;
        use std::ptr::{null, null_mut};

        use super::{
            Bool, DeleteObject, Dword, Handle, Hbitmap, Hicon, Hwnd, ICON_BIG, ICON_SMALL,
            IconInfo, Lparam, Lresult, Uint, WindowIconHost, Wparam, create_fovea_big_hicon,
            create_fovea_small_hicon,
        };

        const WM_GETICON: Uint = 0x007F;
        const WS_POPUP: Dword = 0x8000_0000;
        const WS_EX_TOOLWINDOW: Dword = 0x0000_0080;
        const ERROR_CLASS_ALREADY_EXISTS: Dword = 1410;

        type WndProc = unsafe extern "system" fn(Hwnd, Uint, Wparam, Lparam) -> Lresult;

        #[repr(C)]
        struct WndClassW {
            style: Uint,
            lpfn_wnd_proc: Option<WndProc>,
            cb_cls_extra: i32,
            cb_wnd_extra: i32,
            h_instance: Handle,
            h_icon: Hicon,
            h_cursor: Handle,
            hbr_background: Handle,
            lpsz_menu_name: *const u16,
            lpsz_class_name: *const u16,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> Handle;
            fn GetLastError() -> Dword;
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
            fn CreateWindowExW(
                dw_ex_style: Dword,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: Dword,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                h_wnd_parent: Hwnd,
                h_menu: Handle,
                h_instance: Handle,
                lp_param: *mut c_void,
            ) -> Hwnd;
            fn DestroyWindow(h_wnd: Hwnd) -> Bool;
            fn DefWindowProcW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
            fn SendMessageW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
            fn GetIconInfo(h_icon: Hicon, piconinfo: *mut IconInfo) -> Bool;
        }

        unsafe extern "system" fn test_wnd_proc(
            hwnd: Hwnd,
            msg: Uint,
            w_param: Wparam,
            l_param: Lparam,
        ) -> Lresult {
            // SAFETY: Default handling for the hidden test window.
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }

        #[test]
        fn creates_valid_win32_hicons_and_applies_wm_seticon_to_window() {
            let small = create_fovea_small_hicon().expect("small HICON should be created");
            let big = create_fovea_big_hicon().expect("big HICON should be created");

            for hicon in [small.raw(), big.raw()] {
                let mut info = IconInfo {
                    f_icon: 0,
                    x_hotspot: 0,
                    y_hotspot: 0,
                    hbm_mask: null_mut() as Hbitmap,
                    hbm_color: null_mut() as Hbitmap,
                };
                // SAFETY: `hicon` is a live HICON; any bitmaps returned by `GetIconInfo` are
                // freed immediately via `DeleteObject`.
                let ok = unsafe { GetIconInfo(hicon, &mut info) } != 0;
                assert!(ok, "GetIconInfo must succeed for created HICON");
                assert_eq!(
                    info.f_icon, 1,
                    "created handle must be an icon, not a cursor"
                );
                assert!(!info.hbm_color.is_null());
                assert!(!info.hbm_mask.is_null());
                unsafe {
                    let _ = DeleteObject(info.hbm_color);
                    let _ = DeleteObject(info.hbm_mask);
                }
            }
            drop(small);
            drop(big);

            let class_name: Vec<u16> = "FoveaAppIconTestWindow\0".encode_utf16().collect();
            let title: Vec<u16> = "Fovea Icon Test\0".encode_utf16().collect();
            // SAFETY: Registers a hidden test window class and creates/destroys a local window.
            let hwnd = unsafe {
                let instance = GetModuleHandleW(null());
                let wc = WndClassW {
                    style: 0,
                    lpfn_wnd_proc: Some(test_wnd_proc),
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: instance,
                    h_icon: null_mut(),
                    h_cursor: null_mut(),
                    hbr_background: null_mut(),
                    lpsz_menu_name: null(),
                    lpsz_class_name: class_name.as_ptr(),
                };
                let registered =
                    RegisterClassW(&wc) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS;
                assert!(registered, "register hidden test window class");
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    instance,
                    null_mut(),
                )
            };
            assert!(!hwnd.is_null(), "hidden test window should be created");

            let mut host = WindowIconHost::default();
            assert!(host.apply_to_hwnd(hwnd));
            let small_expected = host.small.as_ref().expect("small icon stored").raw() as Lresult;
            let big_expected = host.big.as_ref().expect("big icon stored").raw() as Lresult;

            // SAFETY: `hwnd` is alive on this thread; `WM_GETICON` returns the handles set above.
            let (got_small, got_big) = unsafe {
                (
                    SendMessageW(hwnd, WM_GETICON, ICON_SMALL, 0),
                    SendMessageW(hwnd, WM_GETICON, ICON_BIG, 0),
                )
            };
            assert_eq!(
                got_small, small_expected,
                "ICON_SMALL must match applied handle"
            );
            assert_eq!(got_big, big_expected, "ICON_BIG must match applied handle");

            // Re-applying to the same HWND is a no-op that preserves the exact same handles.
            assert!(host.apply_to_hwnd(hwnd));
            assert_eq!(
                host.small.as_ref().unwrap().raw() as Lresult,
                small_expected
            );
            assert_eq!(host.big.as_ref().unwrap().raw() as Lresult, big_expected);

            // Destroy window before dropping `host` (matching real app shutdown order).
            // SAFETY: `hwnd` was created on this thread above.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            drop(host);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        ICO_SIZES, build_default_fovea_ico_bytes, encode_ico_dib_frame, render_fovea_icon_bgra,
        render_fovea_icon_rgba,
    };

    fn pixel_rgba(buf: &[u8], size: usize, x: usize, y: usize) -> (u8, u8, u8, u8) {
        let offset = (y * size + x) * 4;
        (
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        )
    }

    #[test]
    fn renders_focal_check_small_and_large_variants_with_clean_alpha_and_geometry() {
        for size in [16u32, 20, 24, 32, 40, 48, 64, 128] {
            let rgba = render_fovea_icon_rgba(size);
            let bgra = render_fovea_icon_bgra(size);
            let side = size as usize;
            assert_eq!(rgba.len(), side * side * 4);
            assert_eq!(bgra.len(), side * side * 4);

            // Verify BGRA is an exact R/B swap of RGBA.
            for (p_rgba, p_bgra) in rgba
                .as_chunks::<4>()
                .0
                .iter()
                .zip(bgra.as_chunks::<4>().0.iter())
            {
                assert_eq!(
                    (p_bgra[2], p_bgra[1], p_bgra[0], p_bgra[3]),
                    (p_rgba[0], p_rgba[1], p_rgba[2], p_rgba[3])
                );
            }

            // All four outer corners must be fully transparent.
            for (x, y) in [(0, 0), (side - 1, 0), (0, side - 1), (side - 1, side - 1)] {
                assert_eq!(
                    pixel_rgba(&rgba, side, x, y),
                    (0, 0, 0, 0),
                    "size {size} corner ({x}, {y}) must be transparent"
                );
            }

            // Rounded corners produce anti-aliased semi-transparent edge pixels.
            assert!(
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 0 && px[3] < 255),
                "size {size} must have anti-aliased edge pixels"
            );

            // Base interior (upper-left quadrant away from ring/check) is opaque indigo-violet
            // (`B > R` and `B > G`).
            let base_x = (side * 24) / 100;
            let base_y = (side * 24) / 100;
            let base = pixel_rgba(&rgba, side, base_x, base_y);
            assert_eq!(base.3, 255, "size {size} base interior must be opaque");
            assert!(
                base.2 > base.0 && base.2 > base.1 && base.2 >= 180,
                "size {size} base interior should be indigo-violet, got {base:?}"
            );

            // Checkmark vertex area near (58.5/128, 78/128) or (14.3/32, 20.3/32) must contain
            // crisp opaque pure-white pixels.
            let has_pure_white_check = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] >= 250 && px[1] >= 250 && px[2] >= 250 && px[3] == 255);
            assert!(
                has_pure_white_check,
                "size {size} must render crisp opaque white checkmark pixels"
            );
        }

        // Clamping lower bound preserves 8x8 safety.
        assert_eq!(render_fovea_icon_rgba(0).len(), 8 * 8 * 4);
        assert_eq!(render_fovea_icon_bgra(0).len(), 8 * 8 * 4);
    }

    #[test]
    fn small_and_large_variants_switch_at_40px_threshold() {
        // Large variant (>= 40px) has an inner highlight stroke at x=7..8 / 128 and outer ring at
        // r=41/128; small variant (< 40px) uses the simplified 32x32 design with larger rounded
        // rect margin ratio and single focus ring. Verify a distinct structural difference right
        // across the 32 -> 40 boundary on the outer retinal ring location `(64, 23)` in 128-grid
        // (~18% from top on the vertical centerline, where small variant has r=10.2 => y=5.8/32).
        let small39 = render_fovea_icon_rgba(39);
        let large40 = render_fovea_icon_rgba(40);
        // At top-left corner of the rounded rect (`u=0.047` vs `u=0.047`), check center-top
        // `(50%, 26.5%)` which is right on the large variant's middle dynamic arc start `(64, 34)`
        // (bright `#E0E7FF` with alpha 0.68), whereas in the small variant `(16, 8.5)` is well
        // inside the ring (`r=7.5` vs `r=10.2`) and away from the checkmark -> darker indigo!
        let small_px = pixel_rgba(&small39, 39, 19, 10);
        let large_px = pixel_rgba(&large40, 40, 20, 10);
        assert!(
            large_px.0 > small_px.0 + 20 && large_px.1 > small_px.1 + 20,
            "40px large variant should draw middle arc at (50%, 26.5%) brighter than 39px small variant: small={small_px:?}, large={large_px:?}"
        );
    }

    #[test]
    fn repository_assets_icon_ico_matches_renderer_and_has_valid_multires_headers() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root from CARGO_MANIFEST_DIR");
        let ico_path = repo_root.join("assets").join("icon.ico");
        let disk_bytes = std::fs::read(&ico_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", ico_path.display()));
        let expected_bytes = build_default_fovea_ico_bytes();

        assert_eq!(
            disk_bytes.len(),
            expected_bytes.len(),
            "assets/icon.ico byte length must match renderer output"
        );
        assert_eq!(
            disk_bytes, expected_bytes,
            "assets/icon.ico bytes must match deterministic Focal Check renderer output"
        );

        // Validate ICONDIR header.
        let u16_at = |at: usize| u16::from_le_bytes(disk_bytes[at..at + 2].try_into().unwrap());
        let u32_at = |at: usize| u32::from_le_bytes(disk_bytes[at..at + 4].try_into().unwrap());
        assert_eq!(u16_at(0), 0, "idReserved");
        assert_eq!(u16_at(2), 1, "idType must be ICO (1)");
        assert_eq!(
            u16_at(4) as usize,
            ICO_SIZES.len(),
            "idCount must equal 7 standard resolutions"
        );

        for (idx, &size) in ICO_SIZES.iter().enumerate() {
            let entry = 6 + idx * 16;
            let expected_dim = if size >= 256 { 0u8 } else { size as u8 };
            assert_eq!(disk_bytes[entry], expected_dim, "bWidth for {size}px");
            assert_eq!(disk_bytes[entry + 1], expected_dim, "bHeight for {size}px");
            assert_eq!(disk_bytes[entry + 2], 0, "bColorCount");
            assert_eq!(disk_bytes[entry + 3], 0, "bReserved");
            assert_eq!(u16_at(entry + 4), 1, "wPlanes");
            assert_eq!(u16_at(entry + 6), 32, "wBitCount");
            let frame_len = u32_at(entry + 8) as usize;
            let frame_off = u32_at(entry + 12) as usize;
            assert!(
                frame_off + frame_len <= disk_bytes.len(),
                "frame {size}px must lie within file bounds"
            );

            // Validate BITMAPINFOHEADER inside each frame.
            assert_eq!(u32_at(frame_off), 40, "biSize for {size}px");
            assert_eq!(u32_at(frame_off + 4), size, "biWidth for {size}px");
            assert_eq!(
                u32_at(frame_off + 8),
                size * 2,
                "biHeight must be 2x height (XOR + AND mask) for {size}px"
            );
            assert_eq!(u16_at(frame_off + 12), 1, "biPlanes for {size}px");
            assert_eq!(u16_at(frame_off + 14), 32, "biBitCount for {size}px");
            assert_eq!(u32_at(frame_off + 16), 0, "BI_RGB for {size}px");
            let mask_stride = (size as usize).div_ceil(32) * 4;
            let expected_frame_len =
                40 + (size as usize) * (size as usize) * 4 + mask_stride * (size as usize);
            assert_eq!(frame_len, expected_frame_len, "frame size for {size}px");
        }
    }

    #[test]
    fn encode_ico_dib_frame_rejects_mismatched_buffers() {
        assert!(encode_ico_dib_frame(0, &[]).is_none());
        assert!(encode_ico_dib_frame(16, &[0u8; 16]).is_none());
    }
}
