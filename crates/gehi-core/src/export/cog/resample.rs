use serde::{Deserialize, Serialize};

/// Overview resampling algorithm used by GDAL COG generation or pure-Rust downsampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverviewResampling {
    #[default]
    Average,
    Nearest,
    Bilinear,
    Cubic,
}

impl OverviewResampling {
    pub(super) const fn as_gdal_str(self) -> &'static str {
        match self {
            Self::Average => "AVERAGE",
            Self::Nearest => "NEAREST",
            Self::Bilinear => "BILINEAR",
            Self::Cubic => "CUBIC",
        }
    }
}

/// Computes the inclusive-start, exclusive-end source row range `[src_y0, src_y1)` needed to
/// resample destination rows `[dst_y0, dst_y0 + batch_h)` of a `dst_w × dst_h` image from a
/// `src_w × src_h` source image using `resampling`.
pub(super) fn needed_src_row_range(
    resampling: OverviewResampling,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    dst_y0: usize,
    batch_h: usize,
) -> (usize, usize) {
    if batch_h == 0 || src_h == 0 || dst_h == 0 {
        return (0, 0);
    }
    let last_dy = (dst_y0 + batch_h - 1).min(dst_h - 1);
    let scale_y = src_h as f64 / dst_h as f64;
    let max_y = src_h - 1;

    match resampling {
        OverviewResampling::Average => {
            if dst_w == (src_w / 2).max(1) && dst_h == (src_h / 2).max(1) {
                let y_start = (dst_y0 * 2).min(max_y);
                let y_end = ((last_dy * 2 + 1).min(max_y) + 1).min(src_h);
                (y_start, y_end)
            } else {
                let y_start = ((dst_y0 as f64) * scale_y).floor() as usize;
                let y_end = (((last_dy + 1) as f64) * scale_y).ceil() as usize;
                (
                    y_start.min(max_y),
                    y_end.clamp(y_start.min(max_y) + 1, src_h),
                )
            }
        }
        OverviewResampling::Nearest => {
            let y_start = ((((dst_y0 as f64) + 0.5) * scale_y).floor() as usize).min(max_y);
            let y_end = ((((last_dy as f64) + 0.5) * scale_y).floor() as usize).min(max_y) + 1;
            (y_start, y_end.min(src_h))
        }
        OverviewResampling::Bilinear => {
            let fy0 = (((dst_y0 as f64) + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
            let y_start = fy0.floor() as usize;
            let fy1 = (((last_dy as f64) + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
            let y_end = ((fy1.floor() as usize) + 1).min(max_y) + 1;
            (y_start, y_end.min(src_h))
        }
        OverviewResampling::Cubic => {
            let max_yi = max_y as isize;
            let fy0 = (((dst_y0 as f64) + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
            let iy0 = fy0.floor() as isize;
            let y_start = (iy0 - 1).clamp(0, max_yi) as usize;
            let fy1 = (((last_dy as f64) + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
            let iy1 = fy1.floor() as isize;
            let y_end = (iy1 + 2).clamp(0, max_yi) as usize + 1;
            (y_start, y_end.min(src_h))
        }
    }
}

/// Resamples destination rows `[dst_y0, dst_y0 + batch_h)` into `dst` (sized `>= batch_h * dst_w * bands`)
/// using a contiguous source window `src_window` containing source rows `[src_y_offset ..]`.
#[allow(clippy::too_many_arguments)]
pub(super) fn downsample_rows_window(
    src_window: &[u8],
    src_y_offset: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_y0: usize,
    batch_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
    resampling: OverviewResampling,
) {
    match resampling {
        OverviewResampling::Average => {
            if dst_w == (src_w / 2).max(1) && dst_h == (src_h / 2).max(1) {
                downsample_box_2x_window(
                    src_window,
                    src_y_offset,
                    src_w,
                    src_h,
                    dst,
                    dst_y0,
                    batch_h,
                    dst_w,
                    bands,
                );
            } else {
                downsample_box_arbitrary_window(
                    src_window,
                    src_y_offset,
                    src_w,
                    src_h,
                    dst,
                    dst_y0,
                    batch_h,
                    dst_w,
                    dst_h,
                    bands,
                );
            }
        }
        OverviewResampling::Nearest => downsample_nearest_window(
            src_window,
            src_y_offset,
            src_w,
            src_h,
            dst,
            dst_y0,
            batch_h,
            dst_w,
            dst_h,
            bands,
        ),
        OverviewResampling::Bilinear => downsample_bilinear_window(
            src_window,
            src_y_offset,
            src_w,
            src_h,
            dst,
            dst_y0,
            batch_h,
            dst_w,
            dst_h,
            bands,
        ),
        OverviewResampling::Cubic => downsample_cubic_window(
            src_window,
            src_y_offset,
            src_w,
            src_h,
            dst,
            dst_y0,
            batch_h,
            dst_w,
            dst_h,
            bands,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn downsample_nearest_window(
    src_window: &[u8],
    src_y_offset: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_y0: usize,
    batch_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) {
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    for ly in 0..batch_h {
        let dy = dst_y0 + ly;
        let sy = ((((dy as f64) + 0.5) * scale_y).floor() as usize).min(src_h - 1);
        let wy = sy - src_y_offset;
        for dx in 0..dst_w {
            let sx = ((((dx as f64) + 0.5) * scale_x).floor() as usize).min(src_w - 1);
            let src_idx = (wy * src_w + sx) * bands;
            let dst_idx = (ly * dst_w + dx) * bands;
            dst[dst_idx..dst_idx + bands].copy_from_slice(&src_window[src_idx..src_idx + bands]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn downsample_bilinear_window(
    src_window: &[u8],
    src_y_offset: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_y0: usize,
    batch_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) {
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    for ly in 0..batch_h {
        let dy = dst_y0 + ly;
        let fy = (((dy as f64) + 0.5) * scale_y - 0.5).clamp(0.0, (src_h - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = fy - (y0 as f64);
        let ry0 = y0 - src_y_offset;
        let ry1 = y1 - src_y_offset;
        for dx in 0..dst_w {
            let fx = (((dx as f64) + 0.5) * scale_x - 0.5).clamp(0.0, (src_w - 1) as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = fx - (x0 as f64);

            let i00 = (ry0 * src_w + x0) * bands;
            let i10 = (ry0 * src_w + x1) * bands;
            let i01 = (ry1 * src_w + x0) * bands;
            let i11 = (ry1 * src_w + x1) * bands;
            let out_idx = (ly * dst_w + dx) * bands;

            for c in 0..bands {
                let top = f64::from(src_window[i00 + c]) * (1.0 - wx)
                    + f64::from(src_window[i10 + c]) * wx;
                let bot = f64::from(src_window[i01 + c]) * (1.0 - wx)
                    + f64::from(src_window[i11 + c]) * wx;
                let val = top * (1.0 - wy) + bot * wy;
                dst[out_idx + c] = val.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[inline]
fn catmull_rom_weight(t: f64) -> f64 {
    let a = t.abs();
    if a < 1.0 {
        1.5 * a * a * a - 2.5 * a * a + 1.0
    } else if a < 2.0 {
        -0.5 * a * a * a + 2.5 * a * a - 4.0 * a + 2.0
    } else {
        0.0
    }
}

#[allow(clippy::too_many_arguments)]
fn downsample_cubic_window(
    src_window: &[u8],
    src_y_offset: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_y0: usize,
    batch_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) {
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    let max_x = (src_w - 1) as isize;
    let max_y = (src_h - 1) as isize;

    for ly in 0..batch_h {
        let dy = dst_y0 + ly;
        let fy = (((dy as f64) + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
        let iy = fy.floor() as isize;
        let ty = fy - (iy as f64);
        let wy = [
            catmull_rom_weight(ty + 1.0),
            catmull_rom_weight(ty),
            catmull_rom_weight(ty - 1.0),
            catmull_rom_weight(ty - 2.0),
        ];

        for dx in 0..dst_w {
            let fx = (((dx as f64) + 0.5) * scale_x - 0.5).clamp(0.0, max_x as f64);
            let ix = fx.floor() as isize;
            let tx = fx - (ix as f64);
            let wx = [
                catmull_rom_weight(tx + 1.0),
                catmull_rom_weight(tx),
                catmull_rom_weight(tx - 1.0),
                catmull_rom_weight(tx - 2.0),
            ];

            let mut acc = [0.0f64; 4];
            let mut w_sum = 0.0f64;
            for (ky, &w_y) in wy.iter().enumerate() {
                let sy = (iy + (ky as isize) - 1).clamp(0, max_y) as usize;
                let ry = sy - src_y_offset;
                for (kx, &w_x) in wx.iter().enumerate() {
                    let sx = (ix + (kx as isize) - 1).clamp(0, max_x) as usize;
                    let w = w_x * w_y;
                    w_sum += w;
                    let idx = (ry * src_w + sx) * bands;
                    for c in 0..bands {
                        acc[c] += f64::from(src_window[idx + c]) * w;
                    }
                }
            }

            let out_idx = (ly * dst_w + dx) * bands;
            let norm = if w_sum.abs() > 1e-12 {
                1.0 / w_sum
            } else {
                1.0
            };
            for c in 0..bands {
                dst[out_idx + c] = (acc[c] * norm).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn downsample_box_2x_window(
    src_window: &[u8],
    src_y_offset: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_y0: usize,
    batch_h: usize,
    dst_w: usize,
    bands: usize,
) {
    for ly in 0..batch_h {
        let dy = dst_y0 + ly;
        let sy0 = (dy * 2).min(src_h - 1) - src_y_offset;
        let sy1 = ((dy * 2 + 1).min(src_h - 1)) - src_y_offset;
        for dx in 0..dst_w {
            let sx0 = (dx * 2).min(src_w - 1);
            let sx1 = (sx0 + 1).min(src_w - 1);
            let i00 = (sy0 * src_w + sx0) * bands;
            let i10 = (sy0 * src_w + sx1) * bands;
            let i01 = (sy1 * src_w + sx0) * bands;
            let i11 = (sy1 * src_w + sx1) * bands;
            let out_idx = (ly * dst_w + dx) * bands;
            for c in 0..bands {
                let sum = u32::from(src_window[i00 + c])
                    + u32::from(src_window[i10 + c])
                    + u32::from(src_window[i01 + c])
                    + u32::from(src_window[i11 + c]);
                dst[out_idx + c] = ((sum + 2) / 4) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn downsample_box_arbitrary_window(
    src_window: &[u8],
    src_y_offset: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_y0: usize,
    batch_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) {
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;

    for ly in 0..batch_h {
        let dy = dst_y0 + ly;
        let y0 = ((dy as f64) * scale_y).floor() as usize;
        let y1 = (((dy + 1) as f64) * scale_y).ceil() as usize;
        let y1 = y1.clamp(y0 + 1, src_h);
        for dx in 0..dst_w {
            let x0 = ((dx as f64) * scale_x).floor() as usize;
            let x1 = (((dx + 1) as f64) * scale_x).ceil() as usize;
            let x1 = x1.clamp(x0 + 1, src_w);
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            let mut sums = [0u32; 4];
            for sy in y0..y1 {
                let ry = sy - src_y_offset;
                for sx in x0..x1 {
                    let idx = (ry * src_w + sx) * bands;
                    for c in 0..bands {
                        sums[c] += u32::from(src_window[idx + c]);
                    }
                }
            }
            let out_idx = (ly * dst_w + dx) * bands;
            for c in 0..bands {
                dst[out_idx + c] = ((sums[c] + count / 2) / count) as u8;
            }
        }
    }
}
