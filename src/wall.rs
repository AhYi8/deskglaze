//! 桌面壁纸采样：顶栏按壁纸明暗选择黑 / 白文字，Dock 的玻璃边缘折射壁纸。
//! 各屏常驻缩略图和配色。只有底部液态玻璃 Dock 需要额外的半分辨率折射像素。
use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex};
use windows::core::HSTRING;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// 静态壁纸的边缘折射强度，和系统模糊独立。
static POWER: AtomicU32 = AtomicU32::new(100);
pub fn set_power(v: f32) { POWER.store((v * 100.0).round() as u32, Relaxed); }
fn power() -> f32 { POWER.load(Relaxed) as f32 / 100.0 }

pub type Pic = (u32, u32, Vec<u8>);
#[derive(Clone)]
pub struct Wall {
    /// 所在屏的左上角
    org: (i32, i32),
    /// 半分辨率像素（BGRX），只有屏幕底部 h 行
    w: i32,
    h: i32,
    /// 第一行对应的半分辨率纵坐标
    y0: i32,
    /// 空路径代表纯色桌面。换样式时从相同缩放、相同裁剪位置补取底边。
    source: String,
    active: bool,
    px: Option<Arc<Vec<u8>>>,
    /// 整张壁纸的缩略图、模糊过的（BGRX）：(宽, 高, 像素)，设置里的小样用
    pub mini: Arc<Pic>,
    pub fog: Arc<Pic>,
    /// 顶栏区域的平均亮度 0..1
    pub top: f32,
    /// 屏幕底边同样高度的平均亮度
    pub bot: f32,
    /// 壁纸里最有代表性的鲜艳颜色，用作强调色
    pub tone: u32,
}
/// 按色相分 24 组，按鲜艳程度投票，取票数最多的一组的平均色，再调到适合做强调色的明暗
pub fn tone(px: &[u8]) -> u32 {
    let mut b = [[0.0f32; 4]; 24];
    for p in px.chunks_exact(4).step_by(37) {
        let c: [f32; 3] = [p[2] as f32 / 255.0, p[1] as f32 / 255.0, p[0] as f32 / 255.0];
        let (hi, lo) = (c.iter().copied().fold(0.0, f32::max), c.iter().copied().fold(1.0, f32::min));
        let d = hi - lo;
        if d < 0.12 { continue; }
        let h = if hi == c[0] { ((c[1] - c[2]) / d).rem_euclid(6.0) } else if hi == c[1] { (c[2] - c[0]) / d + 2.0 } else { (c[0] - c[1]) / d + 4.0 };
        let e = &mut b[(h * 4.0) as usize % 24];
        for i in 0..3 { e[i] += c[i] * d; }
        e[3] += d;
    }
    let m = b.iter().max_by(|a, b| a[3].total_cmp(&b[3])).unwrap();
    // 几乎没有颜色的壁纸：用默认的蓝色
    if m[3] < 1.0 { return 0x0A84FF; }
    let c: [f32; 3] = std::array::from_fn(|i| m[i] / m[3]);
    let (hi, lo) = (c.iter().copied().fold(0.0, f32::max), c.iter().copied().fold(1.0, f32::min));
    // 饱和度拉到 0.72、明度 0.92
    let q = |v: f32| ((((v - lo) / (hi - lo).max(0.001) * 0.72 + 0.28) * 0.92) * 255.0) as u32;
    q(c[0]) << 16 | q(c[1]) << 8 | q(c[2])
}
/// 切换样式只改各屏对折射的需求，不能覆盖正在载入的新壁纸。
#[derive(Default)]
struct Cache {
    walls: HashMap<isize, Arc<Wall>>,
    wanted: Vec<isize>,
    generation: u64,
    waiting: Vec<isize>,
    filling: Vec<isize>,
    retry: bool,
    changed: bool,
}
static WALL: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
/// 界面线程正在画哪块屏
static CUR: AtomicIsize = AtomicIsize::new(0);
pub fn pick(mon: isize) { CUR.store(mon, Relaxed); }
pub fn get() -> Option<Arc<Wall>> { WALL.lock().unwrap().walls.get(&CUR.load(Relaxed)).cloned() }
/// 只有整张壁纸更新时才重算主题和重绘顶栏。单纯补齐底边时只需重绘 Dock。
pub(crate) fn take_changed() -> bool { std::mem::take(&mut WALL.lock().unwrap().changed) }

pub fn lum(b: f32, g: f32, r: f32) -> f32 { b * 0.0722 + g * 0.7152 + r * 0.2126 }

impl Wall {
    pub(crate) fn has_refraction(&self) -> bool { self.active }
    /// 一块地方的平均亮度 0..1；四个数是左、上、右、下占整屏的比例
    pub fn shade(&self, r: [f32; 4]) -> Option<f32> { shade(&self.mini, r) }
    /// 屏幕物理坐标（全桌面）处的颜色，双线性
    pub fn at(&self, x: f32, y: f32) -> [f32; 3] {
        let (x, y) = (x - self.org.0 as f32, y - self.org.1 as f32);
        if let Some(px) = &self.px {
            return sample(px, self.w, self.h, x / 2.0, y / 2.0 - self.y0 as f32);
        }
        // 切到液态玻璃的第一帧直接使用同一张壁纸的现有颜色，补取期间不空白、不等解码。
        let (w, h, px) = &*self.mini;
        if *h < 2 { return [px[0] as f32, px[1] as f32, px[2] as f32]; }
        let (sx, sy) = (x * *w as f32 / (2 * self.w) as f32, y * *h as f32 / (2 * (self.h + self.y0)) as f32);
        sample(px, *w as i32, *h as i32, sx, sy)
    }
}

#[inline]
fn sample(px: &[u8], w: i32, h: i32, x: f32, y: f32) -> [f32; 3] {
    let (x, y) = (x.clamp(0.0, w as f32 - 1.01), y.clamp(0.0, h as f32 - 1.01));
    let (i, j) = (x as i32, y as i32);
    let (u, v) = (x - i as f32, y - j as f32);
    let p = |i: i32, j: i32, c: usize| px[((j * w + i) * 4) as usize + c] as f32;
    std::array::from_fn(|c| (p(i, j, c) * (1.0 - u) + p(i + 1, j, c) * u) * (1.0 - v) + (p(i, j + 1, c) * (1.0 - u) + p(i + 1, j + 1, c) * u) * v)
}

fn shade((w, h, px): &Pic, r: [f32; 4]) -> Option<f32> {
    let (w, h) = (*w as usize, *h as usize);
    if w == 0 || h == 0 || px.len() < w * h * 4 { return None; }
    // 再小也至少看一个点
    let span = |a: f32, b: f32, n: usize| { let i = ((a.clamp(0.0, 1.0) * n as f32) as usize).min(n - 1); i..((b.clamp(0.0, 1.0) * n as f32).ceil() as usize).clamp(i + 1, n) };
    let (xs, ys) = (span(r[0], r[2], w), span(r[1], r[3], h));
    let n = (xs.len() * ys.len()) as f32;
    let sum: f32 = ys.flat_map(|y| xs.clone().map(move |x| (y * w + x) * 4)).map(|i| lum(px[i] as f32, px[i + 1] as f32, px[i + 2] as f32) / 255.0).sum();
    Some(sum / n)
}

/// 玻璃边缘折射的几何，单位是物理像素；o 是位图左上角在屏幕上的位置
struct Edge { hw: f32, hh: f32, rad: f32, cx: f32, cy: f32, band: f32, s: f32, o: (f32, f32) }
impl Edge {
    /// 位图里 (x, y) 处的颜色（预乘 BGRA）；不在边缘那一圈里就是透明
    fn px(&self, w: &Wall, x: i32, y: i32) -> [u8; 4] {
        let (dx, dy) = (x as f32 + 0.5 - self.cx, y as f32 + 0.5 - self.cy);
        let (qx, qy) = (dx.abs() - self.hw + self.rad, dy.abs() - self.hh + self.rad);
        let len = qx.max(0.0).hypot(qy.max(0.0));
        let d = self.rad - len - qx.max(qy).min(0.0);
        if d <= -0.5 || d >= self.band { return [0; 4]; }
        let (nx, ny) = if qx > 0.0 && qy > 0.0 { (qx / len, qy / len) } else if qx > qy { (1.0, 0.0) } else { (0.0, 1.0) };
        let e = 1.0 - (d / self.band).clamp(0.0, 1.0);
        let m = 34.0 * self.s * e * e * power();
        let p = w.at(x as f32 + self.o.0 - nx * dx.signum() * m, y as f32 + self.o.1 - ny * dy.signum() * m);
        let l = lum(p[0], p[1], p[2]);
        let a = (d + 0.5).min(1.0) * e.powf(1.4) * 0.78;
        let c = |k: usize| (((l + (p[k] - l) * 1.45) * 1.05 + 10.0).clamp(0.0, 255.0) * a) as u8;
        [c(0), c(1), c(2), (255.0 * a) as u8]
    }
}

/// 玻璃边缘的折射。Dock 放大时底板每帧都在变宽变窄，但上下两边除去圆角的部分只跟屏幕位置有关：
/// 算过的列留着接着用，每帧只重算两端
#[derive(Default)]
pub struct Bend {
    /// 除了左右位置和宽度，其余都没变才能接着用
    key: [u32; 8],
    /// 留着的第一列在屏幕上的横坐标
    from: i32,
    /// 上下两条边，一行一条
    rows: Vec<Vec<u8>>,
    /// 复用像素输出缓冲，避免 Dock 放大动画每帧分配 ~2 MB Vec
    buf: Vec<u8>,
    ys: Vec<i32>,
    scratch_new: bool,
}
impl Bend {
    /// GPU 位图已经保留最终结果。空闲后归还临时像素，不影响下一帧的边缘采样。
    pub(crate) fn release_scratch(&mut self) {
        self.buf = Vec::new();
        self.ys = Vec::new();
        self.scratch_new = false;
    }

    pub(crate) fn take_scratch_growth(&mut self) -> bool {
        std::mem::take(&mut self.scratch_new)
    }

    /// r 是底板在窗口里的位置和大小，rad 圆角，都是物理像素；org 是窗口在屏幕上的位置。
    /// 返回的位图从 r 的左上角取整处开始，宽高各多出 1 像素
    pub fn draw(&mut self, w: &Arc<Wall>, r: [f32; 4], rad: f32, s: f32, org: (i32, i32)) -> &[u8] {
        let (x0, y0) = (r[0].floor(), r[1].floor());
        let (pw, ph) = (r[2].ceil() as i32 + 1, r[3].ceil() as i32 + 1);
        let (hw, hh) = (r[2] / 2.0, r[3] / 2.0);
        let (rad, band) = (rad.min(hh), (10.0 * s).min(hh));
        let (ox, oy) = (x0 as i32 + org.0, y0 as i32 + org.1);
        let g = Edge { hw, hh, rad, cx: r[0] - x0 + hw, cy: r[1] - y0 + hh, band, s, o: (ox as f32, oy as f32) };
        let (bi, ri) = (band.ceil() as i32 + 1, rad.ceil().max(band.ceil()) as i32 + 1);
        let total = (pw * ph * 4) as usize;
        if self.buf.len() < total {
            // 复用已保温的 GPU 画布时，也要为新一轮的临时像素安排一次空闲回收。
            if self.buf.is_empty() { self.scratch_new = true; }
            self.buf.resize(total, 0);
        }
        let at = |x: i32, y: i32| ((y * pw + x) * 4) as usize;
        // 上下两条边里不受圆角影响的列：[a, b)
        let (a, b) = (ri + 1, pw - ri - 1);
        let edge = |y: i32| y < bi || y >= ph - bi;
        if a < b {
            self.ys.clear();
            self.ys.extend((0..ph).filter(|y| edge(*y)));
            let ys = std::mem::take(&mut self.ys);
            self.grow(w, &g, &ys, (ox + a, ox + b));
            self.ys = ys;
        }
        let mut rows = self.rows.iter();
        let o = &mut self.buf[..total];
        for y in 0..ph {
            // 左右各要重算多宽；中间一段没有折射，直接跳过（清零覆盖上一帧残留）
            let n = if edge(y) { a } else if y >= ri && y < ph - ri { bi } else { ri };
            let row = &mut o[at(0, y)..][..(pw * 4) as usize];
            if n < pw - n {
                for x in 0..n { row[(x * 4) as usize..][..4].copy_from_slice(&g.px(w, x, y)); }
                for x in pw - n..pw { row[(x * 4) as usize..][..4].copy_from_slice(&g.px(w, x, y)); }
                if a < b && edge(y) {
                    if let Some(v) = rows.next() {
                        let k = ((ox + a - self.from) * 4) as usize;
                        let span = ((b - a) * 4) as usize;
                        row[(a * 4) as usize..][..span].copy_from_slice(&v[k..k + span]);
                    }
                } else {
                    row[(n * 4) as usize..((pw - n) * 4) as usize].fill(0);
                }
            } else {
                for x in 0..pw { row[(x * 4) as usize..][..4].copy_from_slice(&g.px(w, x, y)); }
                if a < b && edge(y) {
                    if let Some(v) = rows.next() {
                        let k = ((ox + a - self.from) * 4) as usize;
                        let span = ((b - a) * 4) as usize;
                        row[(a * 4) as usize..][..span].copy_from_slice(&v[k..k + span]);
                    }
                }
            }
        }
        o
    }
    /// 让留着的列盖住屏幕上的 [a, b)，只算缺的
    fn grow(&mut self, w: &Arc<Wall>, g: &Edge, ys: &[i32], (a, b): (i32, i32)) {
        let p = Arc::as_ptr(w) as usize as u64;
        let key = [g.cy.to_bits(), g.hh.to_bits(), g.rad.to_bits(), g.s.to_bits(), g.o.1.to_bits(), p as u32, (p >> 32) as u32, power().to_bits()];
        let end = self.from + self.rows.first().map_or(0, |v| v.len() as i32 / 4);
        // 换了形状、壁纸，或者离得太远接不上：重来
        let fresh = self.key != key || self.rows.len() != ys.len() || a > end || b < self.from;
        if fresh { (self.key, self.from, self.rows) = (key, a, vec![vec![]; ys.len()]); }
        let end = if fresh { a } else { end };
        let ox = g.o.0 as i32;
        for (v, &y) in self.rows.iter_mut().zip(ys) {
            let line = |a: i32, b: i32| (a..b).flat_map(move |x| g.px(w, x - ox, y));
            if a < self.from { v.splice(0..0, line(a, self.from)); }
            if b > end { v.extend(line(end, b)); }
        }
        self.from = self.from.min(a);
    }
}

/// 后台只持有文件名和取样区域，不延长旧壁纸的像素寿命。
struct Strip { mon: isize, path: String, w: i32, h: i32, y0: i32 }
impl Cache {
    fn begin(&mut self, ui: isize, wanted: Vec<isize>) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.filling.clear();
        self.retry = false;
        // 独立图层进程中可能有多个窗口等同一批壁纸。只让最后一次请求发布，全部通知。
        if !self.waiting.contains(&ui) { self.waiting.push(ui); }
        self.wanted = wanted;
        self.reconcile();
        self.generation
    }
    fn finish(&mut self, generation: u64, walls: HashMap<isize, Arc<Wall>>) -> Option<(Vec<isize>, Vec<Strip>)> {
        if self.generation != generation { return None; }
        self.walls = walls;
        self.changed = true;
        let notify = std::mem::take(&mut self.waiting);
        Some((notify, self.reconcile()))
    }
    fn request(&mut self, wanted: Vec<isize>) -> (bool, Vec<Strip>) {
        let changed = self.wanted != wanted;
        // 只有创建线程失败才重试，避免文件已失效时每次拖动设置滑块都去读盘。
        if !changed && !self.retry { return (false, vec![]); }
        self.retry = false;
        self.wanted = wanted;
        (changed, self.reconcile())
    }
    fn spawn_failed(&mut self, generation: u64, screens: &[isize]) {
        if generation != self.generation { return; }
        self.filling.retain(|id| !screens.contains(id));
        self.retry = true;
    }
    /// 允许在载入中途切换样式。旧任务按它开始时的配置取样，发布时重新按最新需求核对。
    fn reconcile(&mut self) -> Vec<Strip> {
        let mut jobs = vec![];
        // 同批且取样条件相同的屏共用 mini。先把已经可用的像素交给新屏，再释放退出的屏。
        for &mon in &self.wanted {
            let Some(wall) = self.walls.get(&mon) else { continue };
            if wall.px.is_some() { continue; }
            let same = |w: &Arc<Wall>| Arc::ptr_eq(&w.mini, &wall.mini);
            let ready = self.walls.values().find_map(|w| if same(w) { w.px.clone() } else { None });
            if ready.is_none() && self.waiting.is_empty() && !wall.source.is_empty()
                && !self.filling.iter().any(|id| self.walls.get(id).is_some_and(same)) {
                self.filling.push(mon);
                jobs.push(Strip { mon, path: wall.source.clone(), w: wall.w, h: wall.h + wall.y0, y0: wall.y0 });
            }
            if !wall.active || ready.is_some() {
                let wall = Arc::make_mut(self.walls.get_mut(&mon).unwrap());
                wall.active = true;
                wall.px = ready;
            }
        }
        for (&mon, wall) in &mut self.walls {
            if wall.active && !self.wanted.contains(&mon) {
                let wall = Arc::make_mut(wall);
                wall.active = false;
                wall.px = None;
            }
        }
        jobs
    }
    fn put_strip(&mut self, generation: u64, mon: isize, px: Option<Vec<u8>>) -> bool {
        if generation != self.generation { return false; }
        self.filling.retain(|id| *id != mon);
        let (Some(w), Some(px)) = (self.walls.get(&mon), px) else { return false; };
        if px.len() != (w.w * w.h * 4) as usize { return false; }
        let (mini, px) = (w.mini.clone(), Arc::new(px));
        let mut changed = false;
        for w in self.walls.values_mut() {
            if w.active && w.px.is_none() && Arc::ptr_eq(&w.mini, &mini) {
                Arc::make_mut(w).px = Some(px.clone());
                changed = true;
            }
        }
        changed
    }
}

fn notify(ui: isize) {
    unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_WALL), LPARAM(0)); }
}
fn fill_strips(ui: isize, generation: u64, jobs: Vec<Strip>) {
    let mut changed = false;
    for s in jobs {
        if WALL.lock().unwrap().generation != generation { break; }
        let px = decode_rows(&s.path, s.w, s.h, s.y0);
        changed |= WALL.lock().unwrap().put_strip(generation, s.mon, px);
    }
    if changed { notify(ui); }
}

/// 只在液态玻璃 Dock 新启用的屏上补取底边。关闭时立即归还，无需重读整桌的壁纸。
pub fn refraction(ui: HWND, wanted: Vec<isize>) -> bool {
    let (generation, changed, jobs) = {
        let mut cache = WALL.lock().unwrap();
        let (changed, jobs) = cache.request(wanted);
        (cache.generation, changed, jobs)
    };
    if !jobs.is_empty() {
        let ui = ui.0 as isize;
        let screens: Vec<_> = jobs.iter().map(|s| s.mon).collect();
        let result = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED);
            fill_strips(ui, generation, jobs);
            if com.is_ok() { CoUninitialize(); }
        });
        if result.is_err() { WALL.lock().unwrap().spawn_failed(generation, &screens); }
    }
    changed
}

/// 同一批只解码一次相同的文件、裁剪尺寸和顶栏取样高度。屏幕原点与是否折射仍然独立。
fn read_batch(all: Vec<(isize, RECT, i32, bool)>, own: &[(RECT, String)], current: impl Fn() -> bool) -> HashMap<isize, Arc<Wall>> {
    let mut groups = HashMap::new();
    for (mon, r, bar, active) in all {
        if !current() { return HashMap::new(); }
        let p = own.iter().find(|p| p.0 == r).map(|p| p.1.clone()).unwrap_or_else(path);
        let key = (p, r.right - r.left, r.bottom - r.top, bar);
        groups.entry(key).or_insert_with(Vec::new).push((mon, (r.left, r.top), active));
    }
    let mut walls = HashMap::new();
    for ((p, w, h, bar), screens) in groups {
        if !current() { return HashMap::new(); }
        let Some(base) = read(&p, w, h, bar, screens.iter().any(|s| s.2)) else { continue };
        for (mon, org, active) in screens {
            let mut wall = Wall { org, active, ..base.clone() };
            if !active { wall.px = None; }
            walls.insert(mon, Arc::new(wall));
        }
    }
    walls
}

/// 后台载入，完成后通知界面。最后一项表示该屏是否需要 Dock 折射。
pub fn load(ui: HWND, all: Vec<(isize, RECT, i32, bool)>) {
    let ui = ui.0 as isize;
    let wanted = all.iter().filter_map(|&(mon, _, _, active)| active.then_some(mon)).collect();
    let generation = WALL.lock().unwrap().begin(ui, wanted);
    let result = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED);
        let own = if all.len() > 1 { each_path().unwrap_or_default() } else { vec![] };
        let m = read_batch(all, &own, || WALL.lock().unwrap().generation == generation);
        let done = WALL.lock().unwrap().finish(generation, m);
        if let Some((listeners, jobs)) = done {
            for id in listeners { notify(id); }
            fill_strips(ui, generation, jobs);
        }
        if com.is_ok() { CoUninitialize(); }
    });
    if result.is_err() {
        let mut cache = WALL.lock().unwrap();
        if generation == cache.generation { cache.waiting.clear(); }
    }
}

/// 每块屏各自的壁纸：(位置, 文件)
unsafe fn each_path() -> windows::core::Result<Vec<(RECT, String)>> {
    use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper};
    let d: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL)?;
    let take = |p: windows::core::PWSTR| { let s = p.to_string().unwrap_or_default(); CoTaskMemFree(Some(p.0 as _)); s };
    let mut v = vec![];
    for i in 0..d.GetMonitorDevicePathCount()? {
        let id = HSTRING::from(take(d.GetMonitorDevicePathAt(i)?));
        // 记着但没接上的显示器取不到位置
        if let (Ok(r), Ok(p)) = (d.GetMonitorRECT(&id), d.GetWallpaper(&id)) { v.push((r, take(p))); }
    }
    Ok(v)
}

fn path() -> String {
    #[cfg(feature = "shot")]
    if let Ok(p) = std::env::var("DESKGLAZE_WALL") { return p; }
    let mut b = [0u16; 520];
    unsafe { let _ = SystemParametersInfoW(SPI_GETDESKWALLPAPER, b.len() as u32, Some(b.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)); }
    String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(0)])
}

fn read(path: &str, sw: i32, sh: i32, bar: i32, active: bool) -> Option<Wall> {
    let (w, h) = (sw / 2, sh / 2);
    if w < 16 || h < 16 { return None; }
    let decoded = decode_rows(path, w, h, 0);
    let source = if decoded.is_some() { path.to_owned() } else { String::new() };
    let px = decoded.unwrap_or_else(|| {
        // 纯色桌面
        let c = unsafe { GetSysColor(COLOR_BACKGROUND) };
        [(c >> 16) as u8, (c >> 8) as u8, c as u8, 255].repeat((w * h) as usize)
    });
    let rows = ((bar / 2).clamp(4, h) * w * 4) as usize;
    let avg = |b: &[u8]| (b.chunks_exact(4).map(|p| lum(p[0] as f32, p[1] as f32, p[2] as f32) as f64).sum::<f64>() / (rows / 4) as f64 / 255.0) as f32;
    let y0 = h - h / 4;
    let mini = shrink(&px, w, h, 480);
    let fog = fog(shrink(&mini.2, mini.0 as i32, mini.1 as i32, 120));
    let strip = (active && !source.is_empty()).then(|| Arc::new(px[(y0 * w * 4) as usize..].to_vec()));
    Some(Wall { org: (0, 0), mini: Arc::new(mini), fog: Arc::new(fog), w, h: h - y0, y0,
        top: avg(&px[..rows]), bot: avg(&px[px.len() - rows..]), tone: tone(&px), source, active, px: strip })
}

/// 缩到不超过 to 宽，每格取平均
fn shrink(px: &[u8], w: i32, h: i32, to: i32) -> Pic {
    let (nw, nh) = if w <= to { (w, h) } else { (to, (h * to / w).max(1)) };
    let mut o = Vec::with_capacity((nw * nh * 4) as usize);
    for y in 0..nh {
        let (a, b) = (y * h / nh, ((y + 1) * h / nh).max(y * h / nh + 1));
        for x in 0..nw {
            let (l, r) = (x * w / nw, ((x + 1) * w / nw).max(x * w / nw + 1));
            let mut s = [0u32; 3];
            for j in a..b { for i in l..r { let p = &px[((j * w + i) * 4) as usize..]; for c in 0..3 { s[c] += p[c] as u32; } } }
            let n = ((b - a) * (r - l)) as u32;
            o.extend([(s[0] / n) as u8, (s[1] / n) as u8, (s[2] / n) as u8, 255]);
        }
    }
    (nw as u32, nh as u32, o)
}
/// 毛玻璃后面看到的样子：糊开，颜色更鲜一点，与系统里的一致
fn fog((w, h, mut px): Pic) -> Pic {
    let (iw, ih) = (w as i32, h as i32);
    for _ in 0..2 {
        for (dx, dy) in [(1, 0), (0, 1)] {
            let from = px.clone();
            for y in 0..ih { for x in 0..iw {
                let mut s = [0u32; 3];
                for d in -3..=3 { let p = &from[(((y + d * dy).clamp(0, ih - 1) * iw + (x + d * dx).clamp(0, iw - 1)) * 4) as usize..]; for c in 0..3 { s[c] += p[c] as u32; } }
                for c in 0..3 { px[((y * iw + x) * 4) as usize + c] = (s[c] / 7) as u8; }
            } }
        }
    }
    for p in px.chunks_exact_mut(4) {
        let l = lum(p[0] as f32, p[1] as f32, p[2] as f32);
        for c in &mut p[..3] { *c = (l + (*c as f32 - l) * 1.4).clamp(0.0, 255.0) as u8; }
    }
    (w, h, px)
}

/// 自检：整张图片，尺寸同屏幕
#[cfg(feature = "shot")]
pub fn picture(w: i32, h: i32) -> Option<Vec<u8>> { decode_rows(&path(), w, h, 0) }

/// 始终按整屏 w × h 缩放，再从 y0 开始取像素。补取时不在内存中生成整张大图。
fn decode_rows(path: &str, w: i32, h: i32, y0: i32) -> Option<Vec<u8>> {
    if path.is_empty() { return None; }
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let s = f.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?.GetFrame(0).ok()?;
        let (mut iw, mut ih) = (0u32, 0u32);
        s.GetSize(&mut iw, &mut ih).ok()?;
        if iw == 0 || ih == 0 { return None; }
        let k = (w as f32 / iw as f32).max(h as f32 / ih as f32);
        let (tw, th) = (((iw as f32 * k).ceil() as i32).max(w), ((ih as f32 * k).ceil() as i32).max(h));
        if tw > 16384 || th > 16384 { return None; }
        let z = f.CreateBitmapScaler().ok()?;
        z.Initialize(&s, tw as u32, th as u32, WICBitmapInterpolationModeFant).ok()?;
        let c = f.CreateFormatConverter().ok()?;
        c.Initialize(&z, &GUID_WICPixelFormat32bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let mut v = vec![0u8; (w * (h - y0) * 4) as usize];
        c.CopyPixels(&WICRect { X: (tw - w) / 2, Y: (th - h) / 2 + y0, Width: w, Height: h - y0 }, w as u32 * 4, &mut v).ok()?;
        Some(v)
    }
}

/// 一次取几行
pub const ROWS: i32 = 3;
/// 几行像素里仅在可见水平区间 `spans`（各自向内缩进 2px 避开遮挡边沿）内的代表色：
/// 每行按亮度取中位数避开文字和图标；再取各行里居中的，避开 Edge 地址栏蓝框这类横贯的细边
fn typical_in(px: &[u8], w: usize, x0: i32, spans: &[(i32, i32)]) -> Option<u32> {
    if w == 0 { return None; }
    let end = x0.saturating_add(w as i32);
    let mid = |mut v: Vec<(u32, u32)>| {
        if v.is_empty() { return None; }
        let m = v.len() / 2;
        Some(*v.select_nth_unstable(m).1)
    };
    let rows: Vec<(u32, u32)> = px.chunks_exact(w * 4).filter_map(|row| {
        let mut v: Vec<(u32, u32)> = Vec::new();
        for &(l, r) in spans {
            let a = l.saturating_add(2).max(x0);
            let b = r.saturating_sub(2).min(end);
            if b - a < 8 { continue; }
            let mut x = a;
            while x < b {
                let i = ((x - x0) * 4) as usize;
                let p = &row[i..i + 4];
                v.push(((lum(p[0] as f32, p[1] as f32, p[2] as f32) * 16.0) as u32, (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32));
                x += 7;
            }
        }
        (v.len() >= 4).then(|| mid(v)).flatten()
    }).collect();
    mid(rows).map(|c| c.1)
}
/// 屏幕上从 y 开始往下几行里，仅限 spans（屏幕物理坐标区间 [l, r)）内的代表色；总露出宽度不足时返回 None
pub fn row_spans(y: i32, spans: &[(i32, i32)]) -> Option<u32> {
    let (mut min_l, mut max_r, mut exposed) = (i32::MAX, i32::MIN, 0i32);
    for &(l, r) in spans {
        if r > l {
            min_l = min_l.min(l);
            max_r = max_r.max(r);
            exposed = exposed.saturating_add(r - l);
        }
    }
    let w = max_r.saturating_sub(min_l);
    if exposed < 32 || w < 32 { return None; }
    unsafe {
        let sd = GetDC(None);
        let md = CreateCompatibleDC(Some(sd));
        let b = CreateCompatibleBitmap(sd, w, ROWS);
        let old = SelectObject(md, b.into());
        let ok = BitBlt(md, 0, 0, w, ROWS, Some(sd), min_l, y, SRCCOPY).is_ok();
        SelectObject(md, old);
        // 一行就有整个屏幕那么宽，不能用给图标准备的限制
        let px = crate::gfx::dib_any(b, 16384).filter(|_| ok).map(|d| d.2);
        let _ = DeleteObject(b.into());
        let _ = DeleteDC(md);
        ReleaseDC(None, sd);
        typical_in(&px?, w as usize, min_l, spans)
    }
}

/// 自检用：屏幕上从 y 开始往下几行像素的代表色
#[cfg(feature = "shot")]
pub fn row(x: i32, y: i32, w: i32) -> Option<u32> {
    if w < 32 { return None; }
    row_spans(y, &[(x, x.saturating_add(w))])
}

/// 驻留基准只解码指定文件，不读取或修改用户桌面。保持与实际配置相同的取样路径。
#[cfg(all(test, not(feature = "shot")))]
pub(crate) fn bench_wall(path: &str, width: i32, height: i32, active: bool) -> Wall {
    let wall = read(path, width, height, 64, active).unwrap();
    assert!(!wall.source.is_empty());
    wall
}

#[cfg(test)]
mod tests {
    use super::*;
    fn typical(px: &[u8], w: usize) -> Option<u32> { typical_in(px, w, 0, &[(0, w as i32)]) }
    #[test]
    fn thin_lines_do_not_tint() {
        // 一行 100 像素：前 n 个是 a，其余是 b
        let row = |a: [u8; 4], n: usize, b: [u8; 4]| (0..100).flat_map(move |i| if i < n { a } else { b }).collect::<Vec<u8>>();
        let (bar, blue, text) = ([0xF7, 0xF7, 0xF7, 255], [0x20, 0x68, 0xE8, 255], [0x20, 0x20, 0x20, 255]);
        let plain = row(bar, 100, bar);
        // 蓝边落在哪一行都不影响；文字、图标占不到一半也不影响
        for i in 0..3 {
            let mut v = vec![plain.clone(), row(text, 30, bar), plain.clone()];
            v[i] = row(bar, 10, blue);
            assert_eq!(typical(&v.concat(), 100), Some(0xF7F7F7), "{i}");
        }
        // 本来就是整片蓝色的窗口仍旧跟着变蓝
        assert_eq!(typical(&row(blue, 100, blue).repeat(3), 100), Some(0xE86820));
        assert_eq!(typical(&[], 100), None);
    }
    #[test]
    fn refraction_follows_each_screen_and_discards_stale_loads() {
        let make = || {
            let mut w = read("", 128, 96, 12, false).unwrap();
            // 模拟原文件可用，后续只核对补取请求，不实际读取磁盘。
            w.source = "file.png".into();
            w.mini = Arc::new((64, 48, [33, 52, 87, 255].repeat(64 * 48)));
            Arc::new(w)
        };
        let mut cache = Cache::default();
        let old = cache.begin(42, vec![1]);
        let generation = cache.begin(43, vec![]);
        assert!(cache.finish(old, HashMap::new()).is_none());
        // 载入期间给副屏打开底边折射，只有副屏需要补取。
        cache.wanted = vec![2];
        let (listeners, jobs) = cache.finish(generation, HashMap::from([(1, make()), (2, make())])).unwrap();
        assert_eq!(listeners, [42, 43]);
        assert_eq!(jobs.len(), 1);
        let s = &jobs[0];
        assert_eq!((s.mon, s.w, s.h, s.y0), (2, 64, 48, 36));
        assert!(!cache.walls[&1].has_refraction() && cache.walls[&2].has_refraction());
        assert_eq!(cache.walls[&2].at(56., 86.), [33., 52., 87.]);
        assert!(cache.reconcile().is_empty());
        let rows = || Some([1, 2, 3, 255].repeat(64 * 12));
        assert!(!cache.put_strip(old, 2, rows()));
        assert!(cache.put_strip(generation, 2, rows()));
        assert_eq!(cache.walls[&2].at(56., 86.), [1., 2., 3.]);
        // 副屏退出后释放像素，保留设置和顶栏的缩略图。主屏请求在完成前取消。
        let pixels = Arc::downgrade(cache.walls[&2].px.as_ref().unwrap());
        let mini = cache.walls[&2].mini.clone();
        cache.wanted = vec![1];
        assert_eq!(cache.reconcile()[0].mon, 1);
        assert!(pixels.upgrade().is_none());
        assert!(Arc::ptr_eq(&mini, &cache.walls[&2].mini));
        cache.wanted.clear();
        assert!(cache.reconcile().is_empty());
        assert!(!cache.put_strip(generation, 1, rows()));
        assert!(cache.walls.values().all(|w| !w.has_refraction() && w.px.is_none()));
    }

    #[test]
    fn refraction_shares_matching_screens_only_within_one_batch() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/plugins/js-island/logo.png");
        let screen = |left, width| RECT { left, top: -48, right: left + width, bottom: 48 };
        let screens = vec![
            (1, screen(-128, 128), 12, false), (2, screen(0, 128), 12, true), (3, screen(128, 128), 12, true),
            (4, screen(256, 96), 12, true), (5, screen(352, 128), 20, true), (6, screen(480, 128), 12, true),
        ];
        let files: Vec<_> = screens.iter().map(|&(id, r, _, _)| (r, if id == 6 { String::new() } else { path.into() })).collect();
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let walls = read_batch(screens.clone(), &files, || true);
        let next = read_batch(screens[..1].to_vec(), &files, || true);
        if com.is_ok() { unsafe { CoUninitialize(); } }
        assert!(read_batch(screens, &files, || false).is_empty());
        let (a, b, c) = (&walls[&1], &walls[&2], &walls[&3]);
        assert!(Arc::ptr_eq(&a.mini, &b.mini) && Arc::ptr_eq(&b.fog, &c.fog));
        assert!(!a.active && a.px.is_none());
        assert!(Arc::ptr_eq(b.px.as_ref().unwrap(), c.px.as_ref().unwrap()));
        assert_eq!(b.at(26., 36.), c.at(154., 36.));
        for other in [&walls[&4], &walls[&5], &walls[&6], &next[&1]] {
            assert!(!Arc::ptr_eq(&a.mini, &other.mini));
        }
        // 折射从两个屏切到另一个屏直接接用。全部关闭后，原像素应随最后一个持有者释放。
        let pixels = Arc::downgrade(b.px.as_ref().unwrap());
        let mut cache = Cache::default();
        let generation = cache.begin(42, vec![2, 3, 4, 5, 6]);
        assert!(cache.finish(generation, walls).unwrap().1.is_empty());
        assert!(cache.request(vec![1]).1.is_empty());
        assert!(Arc::ptr_eq(&pixels.upgrade().unwrap(), cache.walls[&1].px.as_ref().unwrap()));
        assert!(cache.request(vec![]).1.is_empty());
        assert!(pixels.upgrade().is_none());
        // 同批补取也只发一个请求。启动失败时相同配置可以重试，在途时允许请求屏退出。
        let (_, jobs) = cache.request(vec![1, 2]);
        assert_eq!(jobs.len(), 1);
        cache.spawn_failed(generation, &[jobs[0].mon]);
        let (changed, jobs) = cache.request(vec![1, 2]);
        assert!(!changed && jobs.len() == 1);
        assert!(cache.request(vec![2, 3]).1.is_empty());
        assert!(cache.put_strip(generation, jobs[0].mon, Some(vec![1; 64 * 12 * 4])));
        assert!(cache.walls[&1].px.is_none());
        assert!(Arc::ptr_eq(cache.walls[&2].px.as_ref().unwrap(), cache.walls[&3].px.as_ref().unwrap()));
    }

    #[test]
    fn refraction_strip_matches_full_wallpaper_crop_at_4k() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/plugins/js-island/logo.png");
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let active = read(path, 3840, 2160, 64, true);
        let rows = decode_rows(path, 1920, 1080, 810);
        let inactive = read(path, 3840, 2160, 64, false);
        if com.is_ok() { unsafe { CoUninitialize(); } }
        let (active, inactive) = (active.unwrap(), inactive.unwrap());
        let strip = active.px.unwrap();
        assert_eq!(strip.len(), 2_073_600);
        assert!(strip.as_slice() == rows.unwrap().as_slice());
        assert!(inactive.px.is_none());
        assert!(active.mini == inactive.mini && active.fog == inactive.fog);
        assert_eq!((active.top, active.bot, active.tone), (inactive.top, inactive.bot, inactive.tone));
        println!("4K wall BGRA active={} inactive=0 saved={}", strip.len(), strip.len());
    }
    #[test]
    fn shades_by_place() {
        // 左半黑右半白
        let p: Pic = (4, 2, (0..8).flat_map(|i| [if i % 4 < 2 { 0u8 } else { 255 }; 4]).collect());
        let near = |a: Option<f32>, b: f32| (a.unwrap() - b).abs() < 0.01;
        assert!(near(shade(&p, [0.0, 0.0, 0.5, 1.0]), 0.0) && near(shade(&p, [0.5, 0.0, 1.0, 1.0]), 1.0) && near(shade(&p, [0.0, 0.0, 1.0, 1.0]), 0.5));
        // 伸到屏幕外、一点点大也不出错
        assert!(near(shade(&p, [1.2, 1.5, 1.4, 1.9]), 1.0) && near(shade(&p, [0.1, 0.1, 0.1, 0.1]), 0.0));
        assert!(shade(&(0, 0, vec![]), [0.0, 0.0, 1.0, 1.0]).is_none());
    }
    #[test]
    fn accent() {
        // 大片灰色里有一块暗橙：取橙色并提亮
        let mut px = [90u8, 90, 90, 255].repeat(20000);
        px.extend([20u8, 70, 140, 255].repeat(6000));
        let t = tone(&px);
        assert!(t >> 16 > 220 && (t >> 8 & 255) > (t & 255), "{t:06X}");
        assert_eq!(tone(&[90u8, 90, 90, 255].repeat(20000)), 0x0A84FF);
    }
    /// 每个像素都从头算的折射，用来核对 Bend
    fn slow(w: &Wall, r: [f32; 4], rad: f32, s: f32, org: (i32, i32)) -> Vec<u8> {
        let (x0, y0) = (r[0].floor(), r[1].floor());
        let (pw, ph) = (r[2].ceil() as i32 + 1, r[3].ceil() as i32 + 1);
        let key = [x0 as i32 + org.0, y0 as i32 + org.1];
        let (hw, hh, rad) = (r[2] / 2.0, r[3] / 2.0, rad.min(r[3] / 2.0));
        let (cx, cy) = (r[0] - x0 + hw, r[1] - y0 + hh);
        let band = (10.0 * s).min(hh);
        let (bi, ri) = (band.ceil() as i32 + 1, rad.ceil().max(band.ceil()) as i32 + 1);
        let mut o = vec![0u8; (pw * ph * 4) as usize];
        for y in 0..ph {
            let mid = y >= bi && y < ph - bi;
            let skip = if !mid { pw } else if y >= ri && y < ph - ri { bi } else { ri };
            let mut x = 0;
            while x < pw {
                if x == skip && pw - skip > x { x = pw - skip; }
                let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                let (qx, qy) = (dx.abs() - hw + rad, dy.abs() - hh + rad);
                let len = qx.max(0.0).hypot(qy.max(0.0));
                let d = rad - len - qx.max(qy).min(0.0);
                if d > -0.5 && d < band {
                    let (nx, ny) = if qx > 0.0 && qy > 0.0 { (qx / len, qy / len) } else if qx > qy { (1.0, 0.0) } else { (0.0, 1.0) };
                    let e = 1.0 - (d / band).clamp(0.0, 1.0);
                    let m = 34.0 * s * e * e;
                    let p = w.at(x as f32 + key[0] as f32 - nx * dx.signum() * m, y as f32 + key[1] as f32 - ny * dy.signum() * m);
                    let l = lum(p[0], p[1], p[2]);
                    let a = (d + 0.5).min(1.0) * e.powf(1.4) * 0.78;
                    let i = ((y * pw + x) * 4) as usize;
                    for k in 0..3 { o[i + k] = ((l + (p[k] - l) * 1.45) * 1.05 + 10.0).clamp(0.0, 255.0).mul_add(a, 0.0) as u8; }
                    o[i + 3] = (255.0 * a) as u8;
                }
                x += 1;
            }
        }
        o
    }
    #[test]
    fn bend_matches_full_redraw() {
        let wall = |k: i32| Arc::new(Wall { mini: Default::default(), fog: Default::default(), org: (-1920, 0), w: 1920, h: 200, y0: 880, source: String::new(), active: true, px: Some(Arc::new((0..1920 * 200 * 4).map(|i: i32| (i.wrapping_mul(k) >> 7) as u8).collect())), top: 0.0, bot: 0.0, tone: 0 });
        let (w, w2) = (wall(7919), wall(104729));
        let mut b = Bend::default();
        let mut same = |w: &Arc<Wall>, r: [f32; 4], rad: f32, s: f32, org: (i32, i32)| {
            assert!(b.draw(w, r, rad, s, org) == slow(w, r, rad, s, org), "{r:?} rad={rad} s={s}");
            (b.from, b.rows.first().map_or(0, |v| v.len() / 4))
        };
        let org = (-1500, 1850);
        // 放大时的样子：左右两边各动各的，带小数，先变宽再变窄
        let mut n = (0, 0);
        for i in 0..24 {
            let k = (i as f32 / 23.0 * std::f32::consts::PI).sin();
            n = same(&w, [300.0 - 83.7 * k, 120.4, 900.0 + 171.3 * k, 141.2], 42.4, 2.0, org);
        }
        // 变窄以后，最宽时算过的列还留着
        assert!(n.1 > 950, "{n:?}");
        // 整个移走、换壁纸、换高度、换圆角、换缩放、自动隐藏往下滑、窗口挪了，都不能用旧的
        same(&w, [1600.3, 120.4, 300.0, 141.2], 42.4, 2.0, org);
        same(&w2, [1600.3, 120.4, 300.0, 141.2], 42.4, 2.0, org);
        same(&w2, [1600.3, 120.4, 300.0, 120.0], 42.4, 2.0, org);
        same(&w2, [1600.3, 120.4, 300.0, 120.0], 10.0, 2.0, org);
        same(&w2, [1600.3, 120.4, 300.0, 120.0], 10.0, 1.5, org);
        for y in [121.0, 133.7, 190.2] { same(&w2, [1600.3, y, 300.0, 120.0], 10.0, 1.5, org); }
        same(&w2, [1600.3, 190.2, 300.0, 120.0], 10.0, 1.5, (org.0 + 7, org.1 - 3));
        // 很小、很扁、圆角占满：没有中间那段也要对
        for (rw, rh, rad) in [(20.0, 20.0, 10.0), (90.0, 140.0, 70.0), (141.0, 140.0, 99.0), (400.0, 16.0, 8.0), (87.5, 140.0, 42.0), (91.0, 60.0, 0.0)] { same(&w2, [10.6, 5.3, rw, rh], rad, 2.0, org); }
        assert!(b.take_scratch_growth());
        assert!(!b.take_scratch_growth());
        let plate = [300.0, 120.4, 900.0, 141.2];
        let before = b.draw(&w, plate, 42.4, 2.0, org).to_vec();
        assert!(!b.take_scratch_growth());
        b.release_scratch();
        assert_eq!((b.buf.capacity(), b.ys.capacity()), (0, 0));
        assert_eq!(b.draw(&w, plate, 42.4, 2.0, org), before);
        assert!(b.take_scratch_growth());
        assert!(!b.take_scratch_growth());
    }
    #[test]
    fn row_color_only_samples_exposed_spans() {
        // 负坐标副屏：整行 200px，中间 120px 是白色浮窗（遮挡），左右各 40px 是目标窗口深色 #202124
        let x0 = -1920;
        let mut px = Vec::with_capacity(200 * 4);
        for i in 0..200 {
            if (40..160).contains(&i) {
                px.extend([0xFFu8, 0xFF, 0xFF, 0xFF]);
            } else {
                // BGRX for #202124
                px.extend([0x24u8, 0x21, 0x20, 0xFF]);
            }
        }
        // 整行采样会被中间大浮窗拉成纯白；按露出区间采样准确拿到目标窗口色
        assert_eq!(typical_in(&px, 200, x0, &[(x0, x0 + 200)]), Some(0xFFFFFF));
        assert_eq!(typical_in(&px, 200, x0, &[(x0, x0 + 40), (x0 + 160, x0 + 200)]), Some(0x202124));
        // 露出太窄或为空时返回 None，避免把遮挡物或随机单像素当窗口色
        assert_eq!(typical_in(&px, 200, x0, &[(x0, x0 + 10)]), None);
        assert_eq!(typical_in(&px, 200, x0, &[]), None);
    }
    #[test]
    #[ignore = "性能基准：对比旧逐帧整图分配折射与复用缓冲增量 Bend::draw"]
    fn bend_draw_bench() {
        let w = Arc::new(Wall { mini: Default::default(), fog: Default::default(), org: (-1920, 0), w: 1920, h: 200, y0: 880, source: String::new(), active: true, px: Some(Arc::new((0..1920 * 200 * 4).map(|i: i32| (i.wrapping_mul(7919) >> 7) as u8).collect())), top: 0.0, bot: 0.0, tone: 0 });
        let org = (-1500, 1850);
        let rounds = 8usize;
        let frames = 24usize;
        let t0 = std::time::Instant::now();
        let mut s0 = 0usize;
        for _ in 0..rounds {
            for i in 0..frames {
                let k = (i as f32 / (frames - 1) as f32 * std::f32::consts::PI).sin();
                let v = slow(&w, [300.0 - 83.7 * k, 120.4, 900.0 + 171.3 * k, 141.2], 42.4, 2.0, org);
                s0 = s0.wrapping_add(v[0] as usize + v.len());
            }
        }
        let dt_old = t0.elapsed();
        let mut b = Bend::default();
        let t1 = std::time::Instant::now();
        let mut s1 = 0usize;
        for _ in 0..rounds {
            for i in 0..frames {
                let k = (i as f32 / (frames - 1) as f32 * std::f32::consts::PI).sin();
                let v = b.draw(&w, [300.0 - 83.7 * k, 120.4, 900.0 + 171.3 * k, 141.2], 42.4, 2.0, org);
                s1 = s1.wrapping_add(v[0] as usize + v.len());
            }
        }
        let dt_new = t1.elapsed();
        assert_eq!(s0, s1);
        let total = (rounds * frames) as f64;
        eprintln!("BEND_DRAW: old={:.2}us/frame new={:.2}us/frame speedup={:.2}x", dt_old.as_secs_f64() * 1e6 / total, dt_new.as_secs_f64() * 1e6 / total, dt_old.as_secs_f64() / dt_new.as_secs_f64().max(1e-9));
    }
}
