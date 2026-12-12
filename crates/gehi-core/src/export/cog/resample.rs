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

pub(super) fn downsample_image(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
    resampling: OverviewResampling,
) -> Vec<u8> {
    match resampling {
        OverviewResampling::Average => {
            if dst_w == (src_w / 2).max(1) && dst_h == (src_h / 2).max(1) {
                downsample_box_2x(src, src_w, src_h, bands).2
            } else {
                downsample_box_arbitrary(src, src_w, src_h, dst_w, dst_h, bands)
            }
        }
        OverviewResampling::Nearest => downsample_nearest(src, src_w, src_h, dst_w, dst_h, bands),
        OverviewResampling::Bilinear => downsample_bilinear(src, src_w, src_h, dst_w, dst_h, bands),
        OverviewResampling::Cubic => downsample_cubic(src, src_w, src_h, dst_w, dst_h, bands),
    }
}

fn downsample_nearest(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * bands];
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    for dy in 0..dst_h {
        let sy = (((dy as f64) + 0.5) * scale_y).floor() as usize;
        let sy = sy.min(src_h - 1);
        for dx in 0..dst_w {
            let sx = (((dx as f64) + 0.5) * scale_x).floor() as usize;
            let sx = sx.min(src_w - 1);
            let src_idx = (sy * src_w + sx) * bands;
            let dst_idx = (dy * dst_w + dx) * bands;
            dst[dst_idx..dst_idx + bands].copy_from_slice(&src[src_idx..src_idx + bands]);
        }
    }
    dst
}

fn downsample_bilinear(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * bands];
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    for dy in 0..dst_h {
        let fy = (((dy as f64) + 0.5) * scale_y - 0.5).clamp(0.0, (src_h - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = fy - (y0 as f64);
        for dx in 0..dst_w {
            let fx = (((dx as f64) + 0.5) * scale_x - 0.5).clamp(0.0, (src_w - 1) as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = fx - (x0 as f64);

            let i00 = (y0 * src_w + x0) * bands;
            let i10 = (y0 * src_w + x1) * bands;
            let i01 = (y1 * src_w + x0) * bands;
            let i11 = (y1 * src_w + x1) * bands;
            let out_idx = (dy * dst_w + dx) * bands;

            for c in 0..bands {
                let top = f64::from(src[i00 + c]) * (1.0 - wx) + f64::from(src[i10 + c]) * wx;
                let bot = f64::from(src[i01 + c]) * (1.0 - wx) + f64::from(src[i11 + c]) * wx;
                let val = top * (1.0 - wy) + bot * wy;
                dst[out_idx + c] = val.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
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

fn downsample_cubic(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * bands];
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    let max_x = (src_w - 1) as isize;
    let max_y = (src_h - 1) as isize;

    for dy in 0..dst_h {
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
                for (kx, &w_x) in wx.iter().enumerate() {
                    let sx = (ix + (kx as isize) - 1).clamp(0, max_x) as usize;
                    let w = w_x * w_y;
                    w_sum += w;
                    let idx = (sy * src_w + sx) * bands;
                    for c in 0..bands {
                        acc[c] += f64::from(src[idx + c]) * w;
                    }
                }
            }

            let out_idx = (dy * dst_w + dx) * bands;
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
    dst
}

fn downsample_box_2x(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    bands: usize,
) -> (usize, usize, Vec<u8>) {
    let dst_w = (src_w / 2).max(1);
    let dst_h = (src_h / 2).max(1);
    let mut dst = vec![0u8; dst_w * dst_h * bands];

    for dy in 0..dst_h {
        let sy0 = (dy * 2).min(src_h - 1);
        let sy1 = (sy0 + 1).min(src_h - 1);
        for dx in 0..dst_w {
            let sx0 = (dx * 2).min(src_w - 1);
            let sx1 = (sx0 + 1).min(src_w - 1);
            let i00 = (sy0 * src_w + sx0) * bands;
            let i10 = (sy0 * src_w + sx1) * bands;
            let i01 = (sy1 * src_w + sx0) * bands;
            let i11 = (sy1 * src_w + sx1) * bands;
            let out_idx = (dy * dst_w + dx) * bands;
            for c in 0..bands {
                let sum = u32::from(src[i00 + c])
                    + u32::from(src[i10 + c])
                    + u32::from(src[i01 + c])
                    + u32::from(src[i11 + c]);
                dst[out_idx + c] = ((sum + 2) / 4) as u8;
            }
        }
    }
    (dst_w, dst_h, dst)
}

fn downsample_box_arbitrary(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * bands];
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;

    for dy in 0..dst_h {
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
                for sx in x0..x1 {
                    let idx = (sy * src_w + sx) * bands;
                    for c in 0..bands {
                        sums[c] += u32::from(src[idx + c]);
                    }
                }
            }
            let out_idx = (dy * dst_w + dx) * bands;
            for c in 0..bands {
                dst[out_idx + c] = ((sums[c] + count / 2) / count) as u8;
            }
        }
    }
    dst
}
