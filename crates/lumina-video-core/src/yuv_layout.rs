#[derive(Debug, Clone, Copy)]
pub(crate) struct LockedPlane<'a> {
    pub data: &'a [u8],
    pub pixel_stride: usize,
    pub row_stride: usize,
}

pub(crate) fn is_cpu_readable(hardware_buffer_usage: u64) -> bool {
    const CPU_READ_MASK: u64 = 0xF;
    hardware_buffer_usage & CPU_READ_MASK != 0
}

pub(crate) fn plane_span(
    pixel_stride: usize,
    row_stride: usize,
    width: usize,
    height: usize,
) -> Option<usize> {
    let row = width
        .checked_sub(1)?
        .checked_mul(pixel_stride)?
        .checked_add(1)?;
    if pixel_stride == 0 || row_stride < row {
        return None;
    }
    height
        .checked_sub(1)?
        .checked_mul(row_stride)?
        .checked_add(row)
}

fn tight_plane(plane: LockedPlane, width: usize, height: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(width.checked_mul(height)?);
    for row in 0..height {
        let start = row.checked_mul(plane.row_stride)?;
        let len = plane_span(plane.pixel_stride, plane.row_stride, width, 1)?;
        let src = plane.data.get(start..start.checked_add(len)?)?;
        out.extend(src.iter().step_by(plane.pixel_stride));
    }
    Some(out)
}

pub(crate) fn chroma_size(width: usize, height: usize) -> (usize, usize) {
    (width.div_ceil(2), height.div_ceil(2))
}

pub(crate) fn yuv420_planes(
    planes: [LockedPlane; 3],
    width: usize,
    height: usize,
) -> Option<[Vec<u8>; 3]> {
    let [y, u, v] = planes;
    if y.pixel_stride != 1 {
        return None;
    }
    let (cw, ch) = chroma_size(width, height);
    Some([
        tight_plane(y, width, height)?,
        tight_plane(u, cw, ch)?,
        tight_plane(v, cw, ch)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Chroma {
        PlanarCbFirst,
        PlanarCrFirst,
        SemiCbFirst,
        SemiCrFirst,
        Spread,
    }

    const CHROMA: [Chroma; 5] = [
        Chroma::PlanarCbFirst,
        Chroma::PlanarCrFirst,
        Chroma::SemiCbFirst,
        Chroma::SemiCrFirst,
        Chroma::Spread,
    ];

    fn sample(plane: usize, x: usize, y: usize) -> u8 {
        ((x * 7 + y * 13 + plane * 83) % 251) as u8
    }

    fn check(chroma: Chroma, width: usize, height: usize, pad: usize) {
        let (cw, ch) = chroma_size(width, height);
        let y_stride = width + pad;
        let y_len = y_stride * height;
        let (pixel, c_stride) = match chroma {
            Chroma::PlanarCbFirst | Chroma::PlanarCrFirst => (1, cw + pad),
            Chroma::SemiCbFirst | Chroma::SemiCrFirst => (2, 2 * cw + pad),
            Chroma::Spread => (4, 4 * cw + pad),
        };
        let (u_at, v_at) = match chroma {
            Chroma::PlanarCbFirst => (y_len, y_len + c_stride * ch),
            Chroma::PlanarCrFirst => (y_len + c_stride * ch, y_len),
            Chroma::SemiCbFirst => (y_len, y_len + 1),
            Chroma::SemiCrFirst => (y_len + 1, y_len),
            Chroma::Spread => (y_len, y_len + 2),
        };
        let mut memory = vec![0xAA; y_len + 2 * c_stride * ch + 4];
        let offsets = [0, u_at, v_at];
        let strides = [(1, y_stride), (pixel, c_stride), (pixel, c_stride)];
        let sizes = [(width, height), (cw, ch), (cw, ch)];
        for p in 0..3 {
            for y in 0..sizes[p].1 {
                for x in 0..sizes[p].0 {
                    memory[offsets[p] + y * strides[p].1 + x * strides[p].0] = sample(p, x, y);
                }
            }
        }
        let planes = [0, 1, 2].map(|p| {
            let (pixel_stride, row_stride) = strides[p];
            let span = plane_span(pixel_stride, row_stride, sizes[p].0, sizes[p].1).unwrap();
            LockedPlane {
                data: &memory[offsets[p]..offsets[p] + span],
                pixel_stride,
                row_stride,
            }
        });
        let got = yuv420_planes(planes, width, height).unwrap();
        for p in 0..3 {
            let want: Vec<u8> = (0..sizes[p].1)
                .flat_map(|y| (0..sizes[p].0).map(move |x| sample(p, x, y)))
                .collect();
            assert!(
                got[p] == want,
                "plane {p} wrong for {chroma:?} {width}x{height} pad {pad}"
            );
        }
    }

    #[test]
    fn every_locked_yuv420_layout_reads_back_as_tight_y_u_v() {
        for chroma in CHROMA {
            for (width, height) in [(1, 1), (2, 2), (17, 9), (318, 180), (320, 180)] {
                for pad in [0, 1, 16, 64] {
                    check(chroma, width, height, pad);
                }
            }
        }
    }

    #[test]
    fn a_luma_plane_wider_than_a_byte_is_not_read_as_8_bit() {
        let ten_bit = LockedPlane {
            data: &[0; 16],
            pixel_stride: 2,
            row_stride: 4,
        };
        assert_eq!(yuv420_planes([ten_bit; 3], 2, 2), None);
    }

    #[test]
    fn only_buffers_allocated_for_cpu_reads_are_locked() {
        assert!(!is_cpu_readable(0x100));
        assert!(!is_cpu_readable(0x30));
        assert!(is_cpu_readable(0x103));
        assert!(is_cpu_readable(0x2));
    }

    #[test]
    fn layouts_that_cannot_hold_the_plane_are_refused() {
        assert_eq!(plane_span(0, 8, 4, 4), None);
        assert_eq!(plane_span(2, 6, 4, 4), None);
        assert_eq!(plane_span(1, 8, 0, 4), None);
        let short = LockedPlane {
            data: &[0; 3],
            pixel_stride: 1,
            row_stride: 2,
        };
        assert_eq!(yuv420_planes([short; 3], 2, 2), None);
    }
}
