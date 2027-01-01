//! 嵌入面板和灵动岛的插件画布。主程序只合成已经完成的位图，不等插件回复。
use crate::{
    canvas::Op,
    gfx::{Gfx, R},
    live::{Fed, Feed},
};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;

const CACHE: usize = 16 << 20;
const PIXELS: usize = 1024 * 1024;
const ACTIVE: usize = 6;
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Request {
    pub ticket: u64,
    pub size: [f32; 2],
    pub scale: f32,
    pub zoom: f32,
    pub ink: u8,
    pub ops: Vec<Op>,
}
impl Request {
    fn send(&self, feed: &Feed, id: &str) -> bool {
        // 宿主和共享绘制进程都按行首识别 paint。一次序列化后队列直接接管字符串。
        #[derive(serde::Serialize)]
        struct Paint<'a> {
            t: &'static str,
            id: &'a str,
            data: &'a Request,
        }
        serde_json::to_string(&Paint { t: "paint", id, data: self })
            .is_ok_and(|line| feed.send_owned(line) == Fed::New)
    }

    // 过大画布等比降低采样率，绝不允许插件决定任意长度的二进制帧。
    pub fn extent(&self) -> Option<(u32, u32, f32)> {
        let [w, h] = self.size;
        if ![w, h, self.scale, self.zoom]
            .iter()
            .all(|v| v.is_finite() && *v > 0.)
        {
            return None;
        }
        let s = self
            .scale
            .min(4096. / w.max(h))
            .min(((PIXELS - 8192) as f32 / (w * h)).sqrt());
        let (x, y) = ((w * s).ceil() as u32, (h * s).ceil() as u32);
        bytes(x, y).map(|_| (x, y, s))
    }
}
pub fn bytes(w: u32, h: u32) -> Option<usize> {
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    let n = w as usize * h as usize;
    (n <= PIXELS).then_some(n * 4)
}
#[derive(Debug, PartialEq)]
pub struct Frame {
    pub ticket: u64,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

#[derive(Default)]
struct Slot {
    panel: bool,
    request: Option<Request>,
    sent: Option<Instant>,
    ready: Option<Frame>,
    image: Option<ID2D1Bitmap>,
    bytes: usize,
    used: u64,
}
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Ready {
    pub panel: bool,
    pub island: bool,
}
impl Ready {
    fn mark(&mut self, panel: bool) {
        if panel { self.panel = true; } else { self.island = true; }
    }
    fn drain_into(&mut self, target: &mut Self) {
        target.panel |= std::mem::take(&mut self.panel);
        target.island |= std::mem::take(&mut self.island);
    }
}
#[derive(Default)]
struct Client {
    feed: Weak<Feed>,
    clock: u64,
    slots: HashMap<(&'static str, u32, u32), Slot>,
    ready: Ready,
    waiting: Ready,
}
#[derive(Default)]
struct Scope {
    id: String,
    panel: bool,
    next: HashMap<(&'static str, u32), u32>,
}
thread_local! {
    static CLIENTS: RefCell<HashMap<String,Client>> = RefCell::new(HashMap::new());
    static OWNER: RefCell<Scope> = RefCell::new(Scope::default());
}
pub struct Guard(Scope);
impl Drop for Guard {
    fn drop(&mut self) {
        OWNER.with(|o| {
            o.replace(std::mem::take(&mut self.0));
        });
    }
}
pub fn owner(id: &str) -> Guard {
    enter(id, false)
}
pub fn panel_owner(id: &str) -> Guard {
    enter(id, true)
}
fn enter(id: &str, panel: bool) -> Guard {
    Guard(OWNER.with(|o| {
        o.replace(Scope {
            id: id.into(),
            panel,
            ..Default::default()
        })
    }))
}
pub fn attach(id: &str, feed: &Arc<Feed>) {
    CLIENTS.with(|c| {
        c.borrow_mut().insert(
            id.into(),
            Client {
                feed: Arc::downgrade(feed),
                ..Default::default()
            },
        )
    });
}
pub fn detach(id: &str) {
    CLIENTS.with(|c| c.borrow_mut().remove(id));
}
/// 同一插件可能还在灵动岛上显示。只释放弹出面板的帧和位图，保留递增的票号。
pub fn close_panel(id: &str) {
    CLIENTS.with(|c| {
        if let Some(client) = c.borrow_mut().get_mut(id) {
            client.slots.retain(|_, slot| !slot.panel);
            client.ready.panel = false;
            client.waiting.panel = false;
        }
    });
}
pub fn reset() {
    CLIENTS.with(|c| {
        for client in c.borrow_mut().values_mut() {
            client.slots.clear();
            client.ready = Ready::default();
            client.waiting = Ready::default();
        }
    });
}
pub fn active() -> bool {
    OWNER.with(|o| CLIENTS.with(|c| c.borrow().contains_key(&o.borrow().id)))
}
pub fn receive(id: &str, frame: Frame) -> bool {
    CLIENTS.with(|clients| {
        let mut map = clients.borrow_mut();
        let Some(client) = map.get_mut(id) else {
            return false;
        };
        let Some(slot) = client.slots.values_mut().find(|s| {
            s.sent.is_some() && s.request.as_ref().is_some_and(|r| r.ticket == frame.ticket)
        }) else {
            return false;
        };
        if slot
            .request
            .as_ref()
            .and_then(Request::extent)
            .map(|(w, h, _)| (w, h))
            != Some((frame.w, frame.h))
            || bytes(frame.w, frame.h) != Some(frame.pixels.len())
        {
            return false;
        }
        slot.sent = None;
        slot.ready = Some(frame);
        client.ready.mark(slot.panel);
        // 两处共享同一插件的并发上限。归还一个名额时，另一处被挡住的首帧也要重试。
        client.waiting.drain_into(&mut client.ready);
        true
    })
}

pub(crate) fn take_ready() -> Ready {
    CLIENTS.with(|clients| {
        let mut ready = Ready::default();
        for client in clients.borrow_mut().values_mut() {
            client.ready.drain_into(&mut ready);
        }
        ready
    })
}

#[track_caller]
pub fn composite(g: &Gfx, r: R, k: f32, scale: f32, ops: &[Op]) -> bool {
    let loc = std::panic::Location::caller();
    OWNER.with(|owner| {
        CLIENTS.with(|clients| {
            let mut scope = owner.borrow_mut();
            let mut map = clients.borrow_mut();
            let Some(c) = map.get_mut(&scope.id) else {
                return false;
            };
            let addr = (loc.file(), loc.line());
            let i = scope.next.entry(addr).or_default();
            let key = (addr.0, addr.1, *i);
            *i += 1;
            if ops.is_empty() || r.w <= 0. || r.h <= 0. {
                return true;
            }
            c.clock = c.clock.wrapping_add(1);
            let mut allocated = 0;
            let mut queued = 0;
            for item in c.slots.values_mut() {
                allocated += item.bytes + item.ready.as_ref().map_or(0, |f| f.pixels.len());
                if item
                    .sent
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(2))
                {
                    item.sent = None;
                    item.request = None;
                }
                queued += usize::from(item.sent.is_some());
            }
            while allocated > CACHE || c.slots.len() >= 96 && !c.slots.contains_key(&key) {
                let Some((&old, _)) = c
                    .slots
                    .iter()
                    .filter(|(k, v)| **k != key && v.sent.is_none())
                    .min_by_key(|(_, v)| v.used)
                else {
                    break;
                };
                let s = c.slots.remove(&old).unwrap();
                allocated = allocated
                    .saturating_sub(s.bytes + s.ready.as_ref().map_or(0, |f| f.pixels.len()));
            }
            let slot = c.slots.entry(key).or_default();
            slot.panel = scope.panel;
            slot.used = c.clock;
            if let Some(f) = slot.ready.take() {
                slot.bytes = f.pixels.len();
                slot.image = g.bitmap_wh(f.w, f.h, &f.pixels);
            }
            let ink = g.ink.get();
            let same = slot.request.as_ref().is_some_and(|q| {
                q.size == [r.w, r.h]
                    && q.zoom == k
                    && q.scale == scale
                    && q.ink == ink
                    && q.ops == ops
            });
            let needs_frame = !same && slot.sent.is_none();
            if needs_frame && queued >= ACTIVE {
                c.waiting.mark(scope.panel);
            } else if needs_frame {
                let q = Request {
                    ticket: c.clock,
                    size: [r.w, r.h],
                    zoom: k,
                    scale,
                    ink,
                    ops: ops.to_vec(),
                };
                if let Some(feed) = c.feed.upgrade().filter(|_| q.extent().is_some()) {
                    if q.send(&feed, &scope.id) {
                        slot.sent = Some(Instant::now());
                        slot.request = Some(q);
                    } else {
                        c.waiting.mark(scope.panel);
                    }
                }
            }
            if let Some(b) = &slot.image {
                g.image(b, r, 1.);
            }
            true
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_envelope_preserves_the_dispatch_prefix_and_escaped_content() {
        let id = "窗\"口\\\n";
        let q = Request {
            ticket: u64::MAX, size: [40., 20.], scale: 2.5, zoom: 1.25, ink: 2,
            ops: crate::canvas::parse("text 0 0 40 20 12 c fg 星★"),
        };
        let feed = Feed::new(1, 4096);
        assert!(q.send(&feed, id));
        assert!(!q.send(&feed, id));
        let line = feed.next().unwrap();
        assert!(line.starts_with(r#"{"t":"paint","id":"#) && !line.contains('\n'));
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["id"], id);
        assert_eq!(msg["data"], serde_json::to_value(&q).unwrap());
    }

    #[test]
    fn closing_panel_keeps_island_and_rejects_late_pixels() {
        let id = "test-panel";
        let feed = Arc::new(Feed::new(4, 4096));
        attach(id, &feed);
        let _island = owner(id);
        {
            let _panel = panel_owner(id);
            assert!(OWNER.with(|o| o.borrow().panel));
        }
        assert!(!OWNER.with(|o| o.borrow().panel));
        CLIENTS.with(|clients| {
            let mut map = clients.borrow_mut();
            let client = map.get_mut(id).unwrap();
            client.clock = 6;
            for (name, ticket, panel) in [
                ("panel", 1, true), ("island", 2, false), ("both", 3, true),
                ("deferred", 4, false), ("late", 5, true), ("remaining", 6, false),
            ] {
                let slot = client.slots.entry((name, 1, 0)).or_default();
                slot.panel = panel;
                slot.sent = Some(Instant::now());
                slot.request = Some(Request {
                    ticket, size: [1., 1.], scale: 1., zoom: 1., ink: 0, ops: vec![],
                });
            }
        });
        let frame = |ticket| Frame { ticket, w: 1, h: 1, pixels: vec![0; 4] };
        assert!(!receive(id, Frame { w: 2, ..frame(1) }));
        assert_eq!(take_ready(), Ready::default());
        assert!(receive(id, frame(1)));
        assert_eq!(take_ready(), Ready { panel: true, island: false });
        assert!(!receive(id, frame(1)));
        assert_eq!(take_ready(), Ready::default());
        assert!(receive(id, frame(2)) && receive(id, frame(3)));
        assert_eq!(take_ready(), Ready { panel: true, island: true });
        CLIENTS.with(|c| c.borrow_mut().get_mut(id).unwrap().waiting.mark(true));
        assert!(receive(id, frame(4)));
        assert_eq!(take_ready(), Ready { panel: true, island: true });
        close_panel(id);
        assert!(!receive(id, frame(5)));
        assert!(receive(id, frame(6)));
        assert_eq!(take_ready(), Ready { panel: false, island: true });
        assert_eq!(CLIENTS.with(|c| c.borrow()[id].clock), 6);
        detach(id);
    }
}
