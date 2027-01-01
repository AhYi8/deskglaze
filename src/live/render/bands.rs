use super::Reply;
use crate::canvas::{Ink, Op};
use crate::raster::Request as Req;

const MAX_RECTS: usize = 64;
const MAX_PACKET: usize = 256 << 10;
const MAX_COVERAGE: usize = 1 << 20;

impl Reply {
    /// Only for peers that negotiated DGROWS. Between consecutive rectangle
    /// edges the entire scanline is constant, including the transparent gaps.
    pub(crate) fn bands(req: &Req) -> Option<Self> {
        if req.ops.is_empty() || req.ops.len() > MAX_RECTS {
            return None;
        }
        let (w, h, scale) = req.extent()?;
        let (width, height) = (w as usize, h as usize);
        // Avoid fractional clipping, resampling and any rounding of the D2D DPI.
        if scale != req.scale
            || !(0.25..=8.).contains(&scale)
            || 96. * scale / 96. != scale
            || req.size[0] * scale != w as f32
            || req.size[1] * scale != h as f32
        {
            return None;
        }
        let edge = |v: f32, max: usize| {
            let p = v * scale;
            (p >= 0. && p <= max as f32 && p.fract() == 0.).then_some(p as usize)
        };
        let mut rects = Vec::with_capacity(req.ops.len());
        let mut bounds = Vec::with_capacity(req.ops.len() * 2 + 2);
        bounds.extend([0, height]);
        let mut coverage = 0;
        for op in &req.ops {
            let &Op::Rect([x, y, rw, rh, radius], ink) = op else {
                return None;
            };
            let rgb = match ink {
                Ink::Rgb(c) => c,
                Ink::Rgba(c) if c & 255 == 255 => c >> 8,
                _ => return None,
            };
            if radius != 0. {
                return None;
            }
            // Preserve the operation order of canvas::draw and R::d2.
            let (x, y, k) = (x * req.zoom, y * req.zoom, req.zoom);
            let (left, right) = (edge(x, width)?, edge(x + rw * k, width)?);
            let (top, bottom) = (edge(y, height)?, edge(y + rh * k, height)?);
            if left >= right || top >= bottom {
                return None;
            }
            coverage += (right - left) * (bottom - top);
            if coverage > MAX_COVERAGE {
                return None;
            }
            bounds.extend([top, bottom]);
            rects.push((left, right, top, bottom, (rgb | 0xff00_0000).to_le_bytes()));
        }
        bounds.sort_unstable();
        bounds.dedup();
        let literals = bounds.len() - 1;
        let stride = width * 4;
        let mask_len = height.div_ceil(8);
        // DGROWS requires at least one repeat. Reserve the full header budget.
        if literals >= height || 64 + mask_len + literals * stride > MAX_PACKET {
            return None;
        }
        let mut mask = vec![0; mask_len];
        let mut pixels = vec![0; literals * stride];
        for (band, row) in bounds.windows(2).zip(pixels.chunks_exact_mut(stride)) {
            for &(left, right, top, bottom, bgra) in &rects {
                if top <= band[0] && band[0] < bottom {
                    for px in row[left * 4..right * 4].chunks_exact_mut(4) {
                        px.copy_from_slice(&bgra);
                    }
                }
            }
            for y in band[0] + 1..band[1] {
                mask[y / 8] |= 1 << (y % 8);
            }
        }
        Some(Self {
            ticket: req.ticket,
            w,
            h,
            mask,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::render::{read_reply, write_frame};
    use std::io::BufRead;

    fn request(size: [f32; 2], ops: Vec<Op>) -> Req {
        Req {
            ticket: u64::MAX,
            size,
            scale: 1.,
            zoom: 1.,
            ink: 0,
            ops,
        }
    }

    #[test]
    fn bands_round_trip_overlap_transparency_and_scaled_edges() {
        let mut req = request(
            [8., 10.],
            vec![
                Op::Rect([0., 1., 3., 2., 0.], Ink::Rgb(0x123456)),
                Op::Rect([1., 2., 3., 2., 0.], Ink::Rgba(0xabcd_efff)),
            ],
        );
        req.zoom = 2.;
        req.scale = 1.5;
        let reply = Reply::bands(&req).unwrap();
        assert_eq!(reply.pixels.len(), 5 * 12 * 4);
        let mut packet = vec![];
        write_frame(&mut packet, reply).unwrap();
        let mut input = packet.as_slice();
        let mut header = vec![];
        input.read_until(b'\n', &mut header).unwrap();
        assert!(header.starts_with(b"DGROWS "));
        let frame = read_reply(&header, &mut input).unwrap();
        assert!(input.is_empty());
        assert_eq!((frame.ticket, frame.w, frame.h), (req.ticket, 12, 15));
        for (i, px) in frame.pixels.chunks_exact(4).enumerate() {
            let (x, y) = (i % 12, i / 12);
            let expected = if x >= 3 && (6..12).contains(&y) {
                [0xef, 0xcd, 0xab, 255]
            } else if x < 9 && (3..9).contains(&y) {
                [0x56, 0x34, 0x12, 255]
            } else {
                [0; 4]
            };
            assert_eq!(px, expected, "at ({x}, {y})");
        }
    }

    #[test]
    fn bands_fall_back_for_non_exact_draws_and_excessive_work() {
        let rgb = Ink::Rgb(0x123456);
        let unit = [0., 0., 1., 1., 0.];
        for op in [
            Op::Rect(unit, Ink::Accent),
            Op::Rect(unit, Ink::Rgba(0x123456fe)),
            Op::Rect([0., 0., 2., 2., 1.], rgb),
            Op::Rect([0.5, 0., 1., 1., 0.], rgb),
            Op::Rect([0., 0., f32::NAN, 1., 0.], rgb),
            Op::Circle([2., 2., 1.], rgb),
        ] {
            assert!(Reply::bands(&request([8., 8.], vec![op])).is_none());
        }
        let rect = Op::Rect(unit, rgb);
        assert!(Reply::bands(&request([1., 1.], vec![rect.clone()])).is_none());
        assert!(Reply::bands(&request([8., 8.], vec![rect.clone(); 65])).is_none());
        assert!(Reply::bands(&request([8.5, 8.], vec![rect.clone()])).is_none());
        let full = Op::Rect([0., 0., 768., 768., 0.], rgb);
        assert!(Reply::bands(&request([768., 768.], vec![full; 2])).is_none());
        let stripes = (0..8)
            .map(|i| Op::Rect([0., (2 * i + 1) as f32, 1., 1., 0.], rgb))
            .collect();
        assert!(Reply::bands(&request([4096., 128.], stripes)).is_none());
        let tall = Reply::bands(&request([1., 4096.], vec![rect])).unwrap();
        assert_eq!((tall.mask.len(), tall.pixels.len()), (512, 8));
    }
}
