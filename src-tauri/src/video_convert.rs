//! 视频编码用的纯 CPU 辅助函数：BGRA→NV12 转换和 H.264 Annex B 码流检查。
//! 不依赖任何平台 API，可在所有平台上单元测试。

use std::thread;

/// 把 BGRA 帧（行距 `src_width * 4`）转换为 NV12（BT.709、有限范围 16–235，与编码器输入类型声明一致）。
/// `out_width` / `out_height` 必须为偶数且不大于源尺寸；超出部分按左上角裁剪。
pub fn bgra_to_nv12(
    bgra: &[u8],
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let (sw, sh, w, h) = (
        src_width as usize,
        src_height as usize,
        out_width as usize,
        out_height as usize,
    );
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 || w > sw || h > sh {
        return Err(format!("无效的 NV12 输出尺寸 {w}×{h}（源 {sw}×{sh}）"));
    }
    if bgra.len() < sw * sh * 4 {
        return Err("BGRA 数据长度不足".to_string());
    }
    out.resize(w * h * 3 / 2, 0);
    let (y_plane, uv_plane) = out.split_at_mut(w * h);

    let threads = thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, 8);
    // 每个分段的行数必须为偶数，保证 2×2 色度块不跨段。
    let rows_per_band = (h.div_ceil(threads)).div_ceil(2) * 2;

    thread::scope(|scope| {
        for (band, (y_band, uv_band)) in y_plane
            .chunks_mut(rows_per_band * w)
            .zip(uv_plane.chunks_mut(rows_per_band / 2 * w))
            .enumerate()
        {
            let first_row = band * rows_per_band;
            scope.spawn(move || convert_band(bgra, sw, w, first_row, y_band, uv_band));
        }
    });
    Ok(())
}

fn convert_band(
    bgra: &[u8],
    src_width: usize,
    width: usize,
    first_row: usize,
    y_band: &mut [u8],
    uv_band: &mut [u8],
) {
    let rows = y_band.len() / width;
    for pair in 0..rows / 2 {
        let row0 = first_row + pair * 2;
        let src0 = &bgra[row0 * src_width * 4..][..width * 4];
        let src1 = &bgra[(row0 + 1) * src_width * 4..][..width * 4];
        let (y0, rest) = y_band[pair * 2 * width..].split_at_mut(width);
        let y1 = &mut rest[..width];
        let uv = &mut uv_band[pair * width..][..width];
        for x in (0..width).step_by(2) {
            let (mut r_sum, mut g_sum, mut b_sum) = (0_i32, 0_i32, 0_i32);
            for (row, y_row) in [(src0, &mut *y0), (src1, &mut *y1)] {
                for dx in 0..2 {
                    let pixel = &row[(x + dx) * 4..(x + dx) * 4 + 3];
                    let (b, g, r) = (pixel[0] as i32, pixel[1] as i32, pixel[2] as i32);
                    y_row[x + dx] = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(16, 235) as u8;
                    r_sum += r;
                    g_sum += g;
                    b_sum += b;
                }
            }
            let (r, g, b) = ((r_sum + 2) >> 2, (g_sum + 2) >> 2, (b_sum + 2) >> 2);
            uv[x] = (128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8)).clamp(16, 240) as u8;
            uv[x + 1] = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)).clamp(16, 240) as u8;
        }
    }
}

/// 把尺寸向下取偶（H.264 的 4:2:0 编码要求偶数宽高）。
pub fn even_dimension(value: u32) -> u32 {
    (value & !1).max(2)
}

/// 返回 Annex B 码流中出现的 NAL 单元类型（兼容 3 字节和 4 字节起始码）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn annexb_nal_types(data: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut index = 0;
    while index + 3 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            types.push(data[index + 3] & 0x1f);
            index += 3;
        } else {
            index += 1;
        }
    }
    types
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn has_nal_type(data: &[u8], nal_type: u8) -> bool {
    annexb_nal_types(data).contains(&nal_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: usize, height: usize, b: u8, g: u8, r: u8) -> Vec<u8> {
        (0..width * height).flat_map(|_| [b, g, r, 255]).collect()
    }

    #[test]
    fn black_and_white_map_to_limited_range_extremes() {
        let mut out = Vec::new();
        bgra_to_nv12(&solid(4, 4, 0, 0, 0), 4, 4, 4, 4, &mut out).unwrap();
        assert_eq!(out.len(), 4 * 4 * 3 / 2);
        assert!(out[..16].iter().all(|&y| y == 16));
        assert!(out[16..].iter().all(|&c| c == 128));
        bgra_to_nv12(&solid(4, 4, 255, 255, 255), 4, 4, 4, 4, &mut out).unwrap();
        assert!(out[..16].iter().all(|&y| y == 235));
        assert!(out[16..].iter().all(|&c| (127..=129).contains(&c)));
    }

    #[test]
    fn primary_colors_have_expected_chroma_direction() {
        let mut out = Vec::new();
        // 纯红：V 高、U 低。
        bgra_to_nv12(&solid(2, 2, 0, 0, 255), 2, 2, 2, 2, &mut out).unwrap();
        let (u, v) = (out[4], out[5]);
        assert!(v > 200 && u < 120, "u={u} v={v}");
        // 纯蓝：U 高。
        bgra_to_nv12(&solid(2, 2, 255, 0, 0), 2, 2, 2, 2, &mut out).unwrap();
        assert!(out[4] > 200 && out[5] < 140);
    }

    #[test]
    fn multithreaded_conversion_matches_single_band_result_for_large_odd_source() {
        // 源 130×98，裁剪为 128×96：覆盖多线程分段和行距大于输出宽度的情况。
        let (sw, sh) = (130_usize, 98_usize);
        let bgra: Vec<u8> = (0..sw * sh * 4).map(|i| (i * 31 % 251) as u8).collect();
        let mut multi = Vec::new();
        bgra_to_nv12(&bgra, sw as u32, sh as u32, 128, 96, &mut multi).unwrap();
        // 逐像素参考实现。
        let mut expected = vec![0_u8; 128 * 96 * 3 / 2];
        let (y_plane, uv_plane) = expected.split_at_mut(128 * 96);
        convert_band(&bgra, sw, 128, 0, y_plane, uv_plane);
        assert_eq!(multi, expected);
    }

    #[test]
    fn invalid_sizes_are_rejected() {
        let mut out = Vec::new();
        let data = solid(4, 4, 0, 0, 0);
        assert!(bgra_to_nv12(&data, 4, 4, 3, 4, &mut out).is_err());
        assert!(bgra_to_nv12(&data, 4, 4, 6, 4, &mut out).is_err());
        assert!(bgra_to_nv12(&data[..10], 4, 4, 4, 4, &mut out).is_err());
        assert_eq!(even_dimension(1081), 1080);
        assert_eq!(even_dimension(1), 2);
    }

    #[test]
    fn annexb_scanner_finds_parameter_sets_and_idr() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS
            0, 0, 1, 0x68, 3, // PPS（3 字节起始码）
            0, 0, 0, 1, 0x65, 9, 9, 9, // IDR
        ];
        assert_eq!(annexb_nal_types(&stream), vec![7, 8, 5]);
        assert!(has_nal_type(&stream, 5));
        assert!(!has_nal_type(&[0, 0, 0, 1, 0x41, 1], 5));
    }
}
