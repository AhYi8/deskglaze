//! 面板停止绘制后，利用尚未回收的读回纹理，留下至多一张无损压缩的静态帧。
//! 压缩不持有设备锁，不在回包或动画路径执行。源数据只取自本线程的 GPU。
use super::Reply;
use crate::canvas::{Ink, Op, Paint};
use crate::raster::Request;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use windows::Win32::Storage::Compression::*;

const LIMIT: usize = 256 << 10;
const PROCESS_LIMIT: usize = 1 << 20;
// 至多一个空闲任务持有临时原帧。遇忙跳过，任何绘制线程都不等它。
static PACKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
static USED: AtomicUsize = AtomicUsize::new(0);

struct Packed {
    frame: Reply,
    len: usize,
    charge: usize,
}

impl Drop for Packed {
    fn drop(&mut self) {
        USED.fetch_sub(self.charge, Relaxed);
    }
}

impl Packed {
    fn pack(mut frame: Reply, key_bytes: usize) -> Option<Self> {
        let src = &frame.pixels;
        let len = src.len();
        let remaining =
            PROCESS_LIMIT.checked_sub(USED.load(Relaxed) + key_bytes + frame.mask.capacity())?;
        let mut data = vec![0u8; LIMIT.min(len / 2).min(remaining)];
        let mut size = 0;
        unsafe {
            let mut h = COMPRESSOR_HANDLE::default();
            CreateCompressor(COMPRESS_ALGORITHM_XPRESS_HUFF, None, &mut h).ok()?;
            let ok = Compress(
                h,
                Some(src.as_ptr().cast()),
                len,
                Some(data.as_mut_ptr().cast()),
                data.len(),
                &mut size,
            );
            let _ = CloseCompressor(h);
            ok.ok()?;
        }
        data.truncate(size);
        data.shrink_to_fit();
        let charge = key_bytes + frame.mask.capacity() + data.capacity();
        // 只有持有 PACKING 的线程会增加额度，其他线程随时可以归还。
        USED.fetch_add(charge, Relaxed);
        frame.pixels = data;
        Some(Self { frame, len, charge })
    }

    fn unpack(&self, ticket: u64) -> Option<Reply> {
        let f = &self.frame;
        let mut pixels = vec![0u8; self.len];
        let mut size = 0;
        unsafe {
            let mut h = DECOMPRESSOR_HANDLE::default();
            CreateDecompressor(COMPRESS_ALGORITHM_XPRESS_HUFF, None, &mut h).ok()?;
            let ok = Decompress(
                h,
                Some(f.pixels.as_ptr().cast()),
                f.pixels.len(),
                Some(pixels.as_mut_ptr().cast()),
                pixels.len(),
                Some(&mut size),
            );
            let _ = CloseDecompressor(h);
            ok.ok()?;
        }
        (size == self.len).then(|| Reply {
            ticket,
            w: f.w,
            h: f.h,
            mask: f.mask.clone(),
            pixels,
        })
    }
}

// 只接受完全由请求决定的矢量内容。主题色、文字、图标、封面和文件都可能独立改变。
fn eligible(q: &Request) -> bool {
    let fixed = |c: &Ink| matches!(c, Ink::Rgb(_) | Ink::Rgba(_));
    (8..=128).contains(&q.ops.len())
        && q.ops.iter().all(|op| match op {
            Op::Rect(_, c) | Op::Circle(_, c) | Op::Line(_, c) | Op::Ring(_, c) => fixed(c),
            Op::RectEx(_, p, _)
            | Op::CircleEx(_, p, _)
            | Op::LineEx(_, p, _)
            | Op::RRect(_, p, _) => match p {
                Paint::Solid(c, _) => fixed(c),
                Paint::Grad(_, stops) => {
                    (2..=4).contains(&stops.len()) && stops.iter().all(|(_, c, _)| fixed(c))
                }
            },
            _ => false,
        })
}

#[derive(Default)]
pub(crate) struct PanelReplay {
    last: Option<Request>,
    packed: Option<Packed>,
}

impl PanelReplay {
    pub(crate) fn remember(&mut self, q: Request) {
        self.last = eligible(&q).then_some(q);
    }
    pub(crate) fn pending(&self) -> bool {
        self.last.is_some() && self.packed.is_none()
    }
    /// Only contention is retryable. Neither the ticket nor the readback has
    /// been consumed yet, so the next scheduled trim can make another attempt.
    pub(crate) fn idle(&mut self, g: &crate::gfx::Gfx) {
        if self.packed.is_some() { return; }
        let Some(q) = &self.last else { return };
        let Ok(_slot) = PACKING.try_lock() else { return };
        let bytes = q.ops.capacity() * std::mem::size_of::<Op>()
            + q.ops.len() * 4 * std::mem::size_of::<(f32, Ink, f32)>();
        if USED.load(Relaxed) + bytes + 1024 <= PROCESS_LIMIT {
            self.packed = g.idle_reply(q).and_then(|f| Packed::pack(f, bytes));
        }
        if self.packed.is_none() {
            self.last = None;
        }
    }
    pub(crate) fn recall(&mut self, q: &Request) -> Option<Reply> {
        let prev = self.last.as_ref()?;
        if let Some(p) = &self.packed {
            if prev.size == q.size
                && prev.scale == q.scale
                && prev.zoom == q.zoom
                && prev.ink == q.ink
                && prev.ops == q.ops
            {
                if let Some(reply) = p.unpack(q.ticket) {
                    return Some(reply);
                }
            }
        }
        *self = Self::default();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::{Gfx, R, RENDER_CPU};

    fn panel(ticket: u64) -> Request {
        let ops = (0..16)
            .map(|n| {
                Op::RectEx(
                    [0., n as f32 * 8., 128., 8., 1.],
                    Paint::Grad(
                        25.,
                        vec![(0., Ink::Rgb(n * 4000), 1.), (1., Ink::Rgb(0x708090), 1.)],
                    ),
                    0.,
                )
            })
            .collect();
        Request {
            ticket,
            size: [128., 128.],
            scale: 1.5,
            zoom: 1.,
            ink: 0,
            ops,
        }
    }
    fn paint(g: &Gfx, q: &Request) -> Reply {
        let (w, h, scale) = q.extent().unwrap();
        g.panel_reply(q.ticket, w, h, scale, true, |g| {
            crate::canvas::draw(
                g,
                R::new(0., 0., q.size[0], q.size[1]),
                q.zoom,
                scale,
                &q.ops,
                |_, _| None,
            );
        })
        .unwrap()
    }

    #[test]
    fn idle_replay_requires_unchanged_pixels_and_retags_the_reply() {
        let g = Gfx::new(RENDER_CPU).unwrap();
        let mut cache = PanelReplay::default();
        let req = panel(21);
        let original = paint(&g, &req);
        cache.remember(req);
        // Another STA is compressing. Do not block or consume the last ticket.
        {
            let _slot = PACKING.lock().unwrap();
            cache.idle(&g);
            assert!(cache.pending());
        }
        cache.idle(&g);
        assert!(!cache.pending());
        g.release_idle_canvases();
        let replay = cache.recall(&panel(77)).unwrap();
        assert_eq!((replay.ticket, replay.w, replay.h), (77, 192, 192));
        assert_eq!(original.mask, replay.mask);
        assert!(original.pixels == replay.pixels);
        let mut changed = panel(78);
        changed.ops[0] = Op::Circle([1., 1., 1.], Ink::Accent);
        assert!(!eligible(&changed));
        assert!(cache.recall(&changed).is_none() && cache.packed.is_none());
        changed.ops[0] = Op::Cover([1.; 6]);
        assert!(!eligible(&changed));
        changed.ops[0] = Op::Img([1.; 5], "file".into());
        assert!(!eligible(&changed));
        changed.ops[0] = Op::Text(
            [1.; 5],
            crate::canvas::Side::L,
            Ink::Fg,
            "label".into(),
            false,
        );
        assert!(!eligible(&changed));
        let q = panel(88);
        paint(&g, &q);
        cache.remember(q);
        paint(&g, &panel(89));
        cache.idle(&g);
        assert!(cache.last.is_none() && cache.recall(&panel(88)).is_none());
    }
}
