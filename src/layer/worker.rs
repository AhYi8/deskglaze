//! 插件进程的 STA 窗口线程。脚本只将增量写入有界队列，绘图期间不持锁。
use super::*;
use std::sync::{Arc, Mutex};
use windows::core::w;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

pub(crate) enum Output {
    Input(String),
    Notice(Notice),
    Pixels(crate::live::render::Reply),
}
pub(super) struct Bridge(Box<dyn Fn(Output) + Send>, bool);
impl Bridge {
    pub(super) fn input(&self, data: String) {
        (self.0)(Output::Input(data));
    }
    pub(super) fn notice(&self, n: Notice) {
        (self.0)(Output::Notice(n));
    }
}

pub(super) fn interactive(active: bool) {
    use windows::Win32::System::Threading::*;
    if crate::live::render::serving() {
        // 提升正在拖动的那一个窗口线程，不能改变整个绘制服务的优先级。
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), if active { THREAD_PRIORITY_ABOVE_NORMAL } else { THREAD_PRIORITY_NORMAL });
        }
        return;
    }
    let class = if active {
        NORMAL_PRIORITY_CLASS
    } else {
        BELOW_NORMAL_PRIORITY_CLASS
    };
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), class);
    }
}

struct Start {
    id: String,
    dir: std::path::PathBuf,
    wide: bool,
    files: bool,
    bridge: Bridge,
}
#[derive(Default)]
struct Pending {
    layout: Option<Layout>,
    peers: std::collections::HashMap<String, Vec<crate::live::PeerLayer>>,
    patches: Vec<Put>,
    canvases: Vec<crate::raster::Request>,
    commands: Vec<(String, String)>,
    cover_cmd: Option<String>,
    stop: bool,
}
const PATCHES: usize = 64;
struct Mail {
    // 只在直连读线程遇到积压时等待，不能让 JS 或窗口线程等候对方绘制。
    space: std::sync::Condvar,
    pending: Mutex<Pending>,
    event: isize,
}
impl Drop for Mail {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.event as _));
        }
    }
}
impl Mail {
    fn stop(&self) {
        self.pending.lock().unwrap().stop = true;
        self.space.notify_all();
        self.wake();
    }
    fn wake(&self) {
        unsafe {
            let _ = SetEvent(HANDLE(self.event as _));
        }
    }
}
pub(crate) struct Renderer {
    start: Option<Start>,
    mail: Arc<Mail>,
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.mail.stop();
    }
}
fn push_patch(q: &mut Pending, mut p: Put) -> bool {
    if q.patches
        .iter_mut()
        .rev()
        .find(|v| v.name == p.name)
        .is_some_and(|v| v.join(&mut p))
    {
        return true;
    }
    if q.patches.len() >= PATCHES {
        // 删除是顺序屏障，不能跨过删除合并。
        if p.gone {
            q.patches.retain(|old| old.name != p.name);
        }
        if q.patches.len() >= PATCHES {
            return false;
        }
    }
    q.patches.push(p);
    true
}

/// 交接后，管道故障可能意味着任意个已写入的增量或删除没有送达。
/// 结束本实例的回复流，让主进程按现有隔离恢复路径重新加载完整状态。
pub(crate) struct DirectSubmitter(Arc<Mail>);
impl Drop for DirectSubmitter {
    fn drop(&mut self) { self.0.stop(); }
}
impl DirectSubmitter {
    pub(crate) fn submit(&self, p: Put) -> bool {
        let mut q = self.0.pending.lock().unwrap();
        while !q.stop && q.patches.len() >= PATCHES {
            q = self.0.space.wait(q).unwrap();
        }
        if q.stop { return false; }
        let accepted = push_patch(&mut q, p);
        drop(q);
        self.0.wake();
        accepted
    }
}

impl Renderer {
    pub(crate) fn direct(&mut self) -> DirectSubmitter {
        // 主管道首条可能只删除一个不存在的图层，工作线程尚未启动。
        // 空队列仍由 needs_scene 等待，不为这次交接创建设备。
        if self.start.is_some() { self.ensure(); }
        DirectSubmitter(self.mail.clone())
    }
    pub fn new(
        id: String,
        dir: std::path::PathBuf,
        wide: bool,
        files: bool,
        layout: Layout,
        repeated_rows: bool,
        send: impl Fn(Output) + Send + 'static,
    ) -> Option<Self> {
        let event = unsafe { CreateEventW(None, false, false, None).ok()?.0 as isize };
        let pending = Mutex::new(Pending {
            layout: Some(layout),
            ..Default::default()
        });
        Some(Self {
            start: Some(Start {
                id,
                dir,
                wide,
                files,
                bridge: Bridge(Box::new(send), repeated_rows),
            }),
            mail: Arc::new(Mail { pending, event, space: Default::default() }),
        })
    }
    fn ensure(&mut self) {
        if let Some(init) = self.start.take() {
            let mail = self.mail.clone();
            let thread = std::thread::Builder::new()
                .name("plugin-render".into())
                .spawn(move || {
                    if let Err(e) = unsafe { run(init, mail) } {
                        crate::config::log(&format!("插件窗口初始化失败: {e}"));
                        // 共享模式下退出线程即关闭本实例的回复管道，不能终止其他绘制线程。
                        if !crate::live::render::serving() { std::process::exit(1); }
                    }
                });
            if let Err(e) = thread {
                crate::config::log(&format!("无法启动插件绘制线程: {e}"));
                if !crate::live::render::serving() { std::process::exit(1); }
            }
        }
        self.mail.wake();
    }
    pub fn submit(&mut self, p: Put) {
        if p.gone && self.start.is_some() { return; }
        {
            let mut q = self.mail.pending.lock().unwrap();
            if !push_patch(&mut q, p) {
                return;
            }
        }
        self.ensure();
    }
    pub fn peer(&self, id: &str, items: &[crate::live::PeerLayer]) {
        self.mail
            .pending
            .lock()
            .unwrap()
            .peers
            .insert(id.into(), items.to_vec());
        if self.start.is_none() {
            self.mail.wake();
        }
    }
    pub fn paint(&mut self, q: crate::raster::Request) {
        if q.extent().is_none() { return; }
        let mut mail = self.mail.pending.lock().unwrap();
        if mail.canvases.len() < 12 {
            mail.canvases.push(q);
        }
        drop(mail);
        self.ensure();
    }
    pub fn command(&mut self, name: &str, data: &str) {
        {
            let mut q = self.mail.pending.lock().unwrap();
            if name == "@layout" {
                if let Ok(layout) = serde_json::from_str(data) { q.layout = Some(layout); }
            } else if name == "@cover" {
                // 封面可在渲染线程懒启动前到达，单独保留最新一份以免丢失
                q.cover_cmd = Some(data.into());
            } else if self.start.is_none() && q.commands.len() < 64 {
                q.commands.push((name.into(), data.into()));
            }
        }
        if self.start.is_none() {
            self.mail.wake();
        }
    }
}

// 配置变动或设备重建时检查已有玻璃。普通增量只在第一次要求玻璃时提前同步，
// 保证新窗口首帧就能继承材质。显式材质切换仍交给 layer_put 的 sync_layer_effects。
fn check_glass(layers: &[Layer], patches: &[Put]) -> bool {
    if patches.is_empty() { return layers.iter().any(|l| l.glass.is_some()); }
    patches.iter().any(|p| !p.gone && p.glass.is_some_and(|r| r >= 0.))
        && !layers.iter().any(|l| l.glass.is_some())
}

impl Scene {
    fn prepare_glass(&mut self, patches: &[Put]) {
        if check_glass(&self.layers, patches) {
            crate::app::sync_glass(&mut self.g, &self.cfg, &mut self.layers);
        }
    }
    fn layout(&mut self, layout: Layout, ctl: HWND) {
        // 按住时也可能切进游戏。不能等到窗口收到松手才把插件降回后台。
        if self.game_first != layout.game_first {
            self.game_first = layout.game_first;
            if self.layers.iter().any(|l| l.down) { interactive(!self.game_first); }
        }
        let before = self.cfg.render;
        self.cfg.o = layout.opts;
        self.cfg.custom_font.clone_from(&layout.custom_font);
        self.cfg.tones = layout.tones;
        self.tall = layout.tall;
        self.displays = layout
            .screens
            .into_iter()
            .enumerate()
            .map(|(i, d)| {
                let [left, top, right, bottom] = d.rect;
                (
                    d.tag,
                    Spot {
                        at: i.checked_sub(1),
                        mon: d.mon,
                        rect: RECT {
                            left,
                            top,
                            right,
                            bottom,
                        },
                        scale: d.scale,
                        hz: d.hz,
                        full: d.full,
                    },
                )
            })
            .collect();
        if before != self.cfg.render && self.g.revive(self.cfg.render).is_ok() {
            self.icons.clear();
            self.cover_bmp = None;
            self.layer_reset_device();
        }
        crate::app::apply_look(&mut self.g, &self.cfg);
        self.prepare_glass(&[]);
        self.g.dark = layout.dark;
        self.wall(ctl);
        self.layer_tick();
        self.layer_redraw();
    }
    fn wall(&self, ctl: HWND) {
        if self.cfg.accent_auto
            || self
                .layers
                .iter()
                .any(|l| l.deep && self.cfg.desk_ink || l.glass.is_some())
        {
            crate::wall::load(
                ctl,
                self.displays
                    .iter()
                    // 独立图层只取明暗和配色，不绘制 Dock 的壁纸折射。
                    .map(|(_, p)| (p.mon, p.rect, (self.cfg.bar_total() * p.scale) as i32, false))
                    .collect(),
            );
        }
    }
    fn control(&mut self, name: &str, data: &str, ctl: HWND) {
        match name {
            "@redraw" => {
                self.wall(ctl);
                self.layer_redraw();
            }
            "@cover" => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                    let rev = v["rev"].as_u64().unwrap_or(0);
                    let sz = v["size"].as_u64().unwrap_or(0) as u32;
                    let b64 = v["b64"].as_str().unwrap_or_default();
                    let next = if rev == 0 || sz == 0 || sz > 256 || b64.is_empty() {
                        None
                    } else {
                        let expect = (sz as usize) * (sz as usize) * 4;
                        crate::jshost::b64_decode(b64, expect).ok().filter(|px| px.len() == expect).map(|px| (rev, sz, px))
                    };
                    if self.cover_px.as_ref().map(|c| c.0) != next.as_ref().map(|c| c.0) {
                        self.cover_px = next;
                        self.cover_bmp = None;
                        let mut any = false;
                        for l in &mut self.layers {
                            if canvas::uses_cover(&l.draw) { l.dirty = true; any = true; }
                        }
                        if any { self.layer_draw(); }
                    }
                }
            }
            "@pick" => {
                if let Ok((name, active)) = serde_json::from_str::<(String, bool)>(data) {
                    if let Some(l) = self.layers.iter_mut().find(|l| l.name == name) {
                        l.pick = active.then(Instant::now);
                        l.dirty = true;
                        self.layer_draw();
                    }
                }
            }
            "@place" => {
                if let Ok((name, to)) = serde_json::from_str::<(String, (f32, f32))>(data) {
                    if let Some(k) = self.layers.iter().position(|l| l.name == name) {
                        let p = self.spot_or(&self.layers[k].screen);
                        let l = &mut self.layers[k];
                        l.off = (l.off.0 + to.0 - l.at.0, l.off.1 + to.1 - l.at.1);
                        (l.at, l.place, l.dirty) = (to, Some(to), true);
                        let (x, y) = p.pos(to);
                        l.surf.shift(x, y);
                        self.bridge.input(format!(
                            "{{\"name\":{},\"type\":\"place\",\"x\":{:.1},\"y\":{:.1}}}",
                            crate::live::quote(&name),
                            to.0,
                            to.1
                        ));
                        self.layer_draw();
                    }
                }
            }
            "@raise" => {
                if let Some(l) = self
                    .layers
                    .iter()
                    .find(|l| l.name == data && !l.deep && l.surf.shown.get())
                {
                    l.surf.raise();
                }
            }
            #[cfg(feature = "shot")]
            "@shot" => self.shot(data),
            _ => {}
        }
    }
    #[cfg(feature = "shot")]
    fn shot(&mut self, data: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };
        let Some(l) = self
            .layers
            .iter()
            .find(|l| Some(l.name.as_str()) == v["name"].as_str())
        else {
            return;
        };
        let h = l.surf.hwnd.0 as isize;
        if let Some(path) = v["save"].as_str() {
            l.surf.save(std::path::Path::new(path));
        } else if let Some(d) = v["wheel"].as_i64() {
            self.layer_wheel(h, d as i32);
        } else if let Some(kind) = v["kind"].as_str() {
            *crate::shot::CURSOR.lock().unwrap() = serde_json::from_value(v["pt"].clone()).ok();
            self.layer_mouse(h, kind, v["button"].as_u64().unwrap_or_default() as u8);
            *crate::shot::CURSOR.lock().unwrap() = None;
        }
    }
    fn input(&mut self, e: crate::Ev, more: &mut bool) {
        use crate::Ev::*;
        match e {
            Move(h, _, _) => {
                self.layer_mouse(h, "move", 0);
            }
            Leave(h) => {
                self.layer_mouse(h, "leave", 0);
            }
            Down(h, b, _, _) => {
                self.layer_mouse(h, "down", b);
            }
            Up(h, b, _, _) => {
                self.layer_mouse(h, "up", b);
            }
            Cancel(h) => {
                self.layer_mouse(h, "cancel", 0);
            }
            Wheel(h, d) => {
                self.layer_wheel(h, d);
            }
            Drop(h, files, _, _) if self.files => {
                if let Some(l) = self
                    .layers
                    .iter()
                    .find(|l| l.surf.hwnd.0 as isize == h && l.takes_files)
                {
                    let paths = files
                        .into_iter()
                        .filter(|f| f.len() < 4096)
                        .take(16)
                        .collect();
                    self.bridge.notice(Notice::Drop(l.name.clone(), paths));
                }
            }
            Note(crate::NOTE_ICON) => *more = true,
            Note(crate::NOTE_WALL) => {
                if self.cfg.accent_auto {
                    if let Some(w) = crate::wall::get() {
                        self.g.accent = rgba(w.tone, 1.);
                    }
                }
                self.layer_redraw();
            }
            _ => {}
        }
    }
    // 帧写入本插件专属的回复管道，慢接收端不会占用别的窗口线程。
    fn paint(&self, surface: &mut Option<Surface>, req: &crate::raster::Request) -> bool {
        let Some((w, h, scale)) = req.extent() else {
            return true;
        };
        drew();
        let mut files = std::collections::HashMap::new();
        let (mut pending, mut pixels) = (0, 0);
        for (f, n) in canvas::pics(&req.ops, req.zoom, req.scale) {
            if files.contains_key(&(f, n)) { continue; }
            // 小图并行排队，大图限制本轮待解码总量。下一次图标通知到达时继续。
            if pending >= 8 || pixels + n * n > 2048 * 2048 { return false; }
            let image = self.pic_path(f).map_or(AppIcon::Missing, |p| self.icons.picture(&p, n, true));
            if matches!(image, AppIcon::Wait) {
                pending += 1;
                pixels += n * n;
            }
            files.insert((f, n), image);
        }
        if pending > 0 { return false; }
        let draw = |g: &Gfx| {
            g.ink.set(req.ink);
            canvas::draw(
                g,
                R::new(0., 0., req.size[0], req.size[1]),
                req.zoom,
                req.scale,
                &req.ops,
                |f, n| match files.get(&(f, n)) {
                    Some(AppIcon::Ready(b)) => Some(b.clone()),
                    _ => None,
                },
            );
            g.ink.set(0);
        };
        let reply = if self.g.kind == crate::gfx::RENDER_OLD {
            // 旧版软件绘制需要 DC，保留原有回退路径。
            if surface.is_none() { *surface = Surface::bare(crate::SURF_CLASS, false, scale).ok(); }
            let Some(buf) = surface else { return true };
            buf.scale = scale;
            buf.place(0, 0, w as i32, h as i32);
            if !buf.draw_hidden(&self.g, 255, draw) { return !self.g.lost.get(); }
            buf.pixels().filter(|b| Some(b.len()) == crate::raster::bytes(w, h))
                .map(|pixels| crate::raster::Frame { ticket: req.ticket, w, h, pixels }.into())
        } else {
            self.g.panel_reply(req.ticket, w, h, scale, self.bridge.1, draw)
        };
        if let Some(frame) = reply {
            (self.bridge.0)(Output::Pixels(frame));
            return true;
        }
        // 设备丢失时在下一轮重建设备后重试，避免首张面板一直空白。
        !self.g.lost.get()
    }
}

// 动画常常只改像素。原地更新快照，窗口未变时不分配字符串或列表。
fn update_windows(layers: &[Layer], windows: &mut Vec<Window>) -> bool {
    let mut changed = windows.len() != layers.len();
    windows.truncate(layers.len());
    for (i, l) in layers.iter().enumerate() {
        // 新建和更新共用同一份字段，避免新增字段时漏掉变化通知。
        macro_rules! snapshot {
            ($($field:ident: $value:expr),+ $(,)?) => {
                if let Some(w) = windows.get_mut(i) {
                    $(if w.$field != $value {
                        w.$field.clone_from(&($value));
                        changed = true;
                    })+
                } else {
                    windows.push(Window { $($field: ($value).clone()),+ });
                }
            };
        }
        snapshot! {
            name: l.name, at: l.at, size: l.size, screen: l.screen,
            hit: l.hit, deep: l.deep, shown: l.surf.shown.get(), files: l.takes_files,
            hwnd: l.surf.hwnd.0 as isize, x: l.surf.x, y: l.surf.y,
            w: l.surf.w, h: l.surf.h, scale: l.surf.scale,
        }
    }
    changed
}

const TRIM_AFTER: Duration = Duration::from_secs(5);
/// 整个绘制进程这么久没画过东西，才把驱动和堆攒着的内存还给系统
const QUIET: Duration = Duration::from_secs(15);
/// 进程里所有插件共用：最后一次画是什么时候，画完以后还过没有
static DRAWN: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
/// 要画东西了
pub(super) fn drew() { *DRAWN.lock().unwrap() = Some((Instant::now(), false)); }
/// 安静够久、而且还没还过
fn quiet(v: Option<(Instant, bool)>, now: Instant) -> bool { v.is_some_and(|(at, done)| !done && now.saturating_duration_since(at) >= QUIET) }
/// 都不画了就还一次内存。其他插件还在画时，由它们自己的清理定时负责。
fn give_back(g: &Gfx) {
    {
        let mut v = DRAWN.lock().unwrap();
        if !quiet(*v, Instant::now()) { return; }
        if let Some(v) = v.as_mut() { v.1 = true; }
    }
    g.relax();
    trim_process();
}

fn trim_process() {
    use windows::Win32::System::Memory::{GetProcessHeap, HeapCompact, HEAP_FLAGS};
    unsafe {
        if let Ok(h) = GetProcessHeap() { let _ = HeapCompact(h, HEAP_FLAGS(0)); }
        let _ = windows::Win32::System::ProcessStatus::EmptyWorkingSet(windows::Win32::System::Threading::GetCurrentProcess());
    }
}

// 最后一次清理按本场景完成工作的时间算，必定晚于或等于它最后调用 drew 的时间加 QUIET。
fn next_trim(now: Instant, last_work: Instant, again: bool) -> Option<Instant> {
    let end = last_work + QUIET;
    if now < end { Some((now + TRIM_AFTER).min(end)) }
    else { again.then_some(now + TRIM_AFTER) }
}

// 可见图层照常检查桌面层级、鼠标和位置。全隐藏时只等位图回收或新的布局、内容通知。
fn next_tick(layers: &[Layer], tick: Instant, open: impl Fn(&Layer) -> bool) -> Option<Instant> {
    let mut rest: Option<Instant> = None;
    for l in layers {
        if l.surf.shown.get() || l.down || l.met.is_some() || (l.dirty || l.stale) && open(l) {
            return Some(tick);
        }
        if l.surf.w.saturating_mul(l.surf.h) > 1 {
            let Some(hid) = l.hid else { return Some(tick) };
            let due = (hid + Duration::from_secs(REST)).max(tick);
            rest = Some(rest.map_or(due, |t| t.min(due)));
        }
    }
    rest
}

// 只使用嵌入画布的插件不需要检查鼠标和桌面窗口。资源清理完毕后可一直等消息。
fn wait_ms(now: Instant, deadlines: [Option<Instant>; 3], more: bool, painting: bool) -> u32 {
    let timeout = if more { 1 } else if painting { 6 } else { u32::MAX };
    let Some(at) = deadlines.into_iter().flatten().min() else { return timeout };
    let ms = at.saturating_duration_since(now).as_nanos().div_ceil(1_000_000);
    ms.clamp(1, timeout as u128) as u32
}

// A failed image lookup rotates the request to the back. Count only the
// prefix through the newest arrival, so retries alone cannot busy-loop.
fn pending_after_batch(previous: usize, queued: usize, arrived: bool) -> usize {
    (if arrived { queued } else { previous }).saturating_sub(3)
}

fn frame_rate(game_first: bool, hz: u32) -> u32 {
    if game_first { 20 } else { hz.clamp(60, 240) }
}

// 简单面板在自己的回复线程上直接生成行包。后续若需要图层或完整画布，
// 仍由同一线程创建窗口，STA 通知、管道顺序和挂起的布局/封面都保持不变。
fn needs_scene(bridge: &Bridge, mail: &Mail) -> Option<PanelSize> {
    use windows::Win32::System::Threading::WaitForSingleObject;
    // 还没有完整场景时也沿用 15 秒的一次性堆清理。开始硬件绘制后，
    // 由真正的绘制线程统一回收，不抢占其共享设备的清理时机。
    static LAST_SIMPLE: Mutex<Option<Instant>> = Mutex::new(None);
    let mut trim = None;
    let mut size = PanelSize::default();
    while bridge.1 {
        let mut pending = mail.pending.lock().unwrap();
        if pending.stop { return None; }
        if !pending.patches.is_empty() || !pending.commands.is_empty() { break; }
        if pending.canvases.is_empty() {
            drop(pending);
            let wait = wait_ms(Instant::now(), [trim, None, None], false, false);
            match unsafe { WaitForSingleObject(HANDLE(mail.event as _), wait) } {
                WAIT_FAILED => break,
                WAIT_TIMEOUT => {
                    trim = None;
                    let mut last = LAST_SIMPLE.lock().unwrap();
                    if last.is_some_and(|t| t.elapsed() >= QUIET) {
                        *last = None;
                        drop(last);
                        if DRAWN.lock().unwrap().is_none() { trim_process(); }
                    }
                }
                _ => {}
            }
            continue;
        }
        let req = pending.canvases.remove(0);
        drop(pending);
        let Some(reply) = crate::live::render::Reply::bands(&req) else {
            mail.pending.lock().unwrap().canvases.insert(0, req);
            break;
        };
        if let Some((w, h, _)) = req.extent() { size.note(w, h); }
        (bridge.0)(Output::Pixels(reply));
        if DRAWN.lock().unwrap().is_none() {
            let now = Instant::now();
            *LAST_SIMPLE.lock().unwrap() = Some(now);
            trim = Some(now + QUIET);
        }
    }
    Some(size)
}

unsafe fn run(init: Start, mail: Arc<Mail>) -> windows::core::Result<()> {
    let Some(size) = needs_scene(&init.bridge, &mail) else { return Ok(()) };
    OleInitialize(None)?;
    let hi: HINSTANCE = GetModuleHandleW(None)?.into();
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(crate::surf_proc),
        hInstance: hi,
        lpszClassName: crate::SURF_CLASS,
        ..Default::default()
    });
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(crate::ctl_proc),
        hInstance: hi,
        lpszClassName: crate::CTL_CLASS,
        ..Default::default()
    });
    // 图层的毛玻璃垫在单独的窗口上，少了这个类就只能退回纯色
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(crate::plain_proc),
        hInstance: hi,
        lpszClassName: crate::GLASS_CLASS,
        ..Default::default()
    });
    let ctl = crate::ctl_window(w!("plugin-render"))?;
    let initial = mail.pending.lock().unwrap().layout.take().unwrap();
    let mut scene = Scene {
        id: init.id,
        dir: init.dir,
        bridge: init.bridge,
        wide: init.wide,
        files: init.files,
        displays: vec![],
        game_first: false,
        tall: 0,
        peers: Default::default(),
        layers: vec![],
        icons: Icons::deferred(ctl),
        g: Gfx::new(initial.opts.render)?,
        cfg: crate::config::Config {
            o: initial.opts, custom_font: initial.custom_font.clone(),
            ..Default::default()
        },
        layer_due: false,
        layer_schedule: Default::default(),
        cover_px: None,
        cover_bmp: None,
        paths: Default::default(),
    };
    size.resume(&scene.g);
    scene.layout(initial, ctl);
    let mut windows = vec![];
    let mut pending = Pending::default();
    let mut surface = None;
    let mut replay = crate::live::render::PanelReplay::default();
    let mut canvases = std::collections::VecDeque::new();
    let mut fresh = 0;
    let mut more = false;
    let mut next = Instant::now();
    let mut tick = next;
    let mut trim = Some(next + TRIM_AFTER);
    let mut last_work = next;
    let mut last_canvas: Option<Instant> = None;
    let mut pack_at = None;
    let handles = [HANDLE(mail.event as _)];
    loop {
        // 窗口回调重入时只入队，回到循环再处理。
        let mut m = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            if m.message == WM_QUIT {
                break;
            }
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        pending.layout = None;
        pending.cover_cmd = None;
        pending.stop = false;
        pending.peers.clear();
        pending.patches.clear();
        pending.canvases.clear();
        pending.commands.clear();
        {
            let mut incoming = mail.pending.lock().unwrap();
            if incoming.stop { break; }
            std::mem::swap(&mut pending, &mut *incoming);
        }
        if pending.patches.len() >= PATCHES { mail.space.notify_all(); }
        if pending.layout.is_some() || !pending.patches.is_empty() || scene.g.lost.get() {
            replay = Default::default();
            pack_at = None;
        }
        if let Some(layout) = pending.layout.take() {
            scene.layout(layout, ctl);
        }
        if let Some(cover) = pending.cover_cmd.take() {
            scene.control("@cover", &cover, ctl);
        }
        for (id, items) in pending.peers.drain() {
            if items.is_empty() {
                scene.peers.remove(&id);
            } else {
                scene.peers.insert(id, items);
            }
        }
        if !pending.patches.is_empty() {
            scene.prepare_glass(&pending.patches);
            let had_wall = scene.layers.iter().any(|l| l.deep || l.glass.is_some());
            scene.layer_put(std::mem::take(&mut pending.patches));
            if !had_wall && scene.layers.iter().any(|l| l.deep || l.glass.is_some()) {
                scene.wall(ctl);
            }
        }
        let before = canvases.len();
        for q in pending.canvases.drain(..) {
            if canvases.len() < 16 {
                canvases.push_back(q);
            }
        }
        for (name, data) in pending.commands.drain(..) {
            scene.control(&name, &data, ctl);
        }
        while let Some(e) = crate::QUEUE.with(|q| q.borrow_mut().pop_front()) {
            scene.input(e, &mut more);
        }
        let uploaded = more;
        if more {
            more = scene.icons.drain_layer_pics(&scene.g);
            scene.layer_draw();
        }
        let now = Instant::now();
        if !scene.layers.is_empty() && now >= tick {
            scene.layer_tick();
            tick = now + Duration::from_millis(LOOK as u64);
        }
        let lost = scene.g.lost.get();
        if lost {
            scene.g.revive(scene.cfg.render)?;
            scene.icons.clear();
            scene.cover_bmp = None;
            scene.prepare_glass(&[]);
            scene.layer_reset_device();
            scene.layer_redraw();
        }
        let painting = !canvases.is_empty();
        // 仅删除最后一个玻璃图层时，其余静止图层未必重绘。窗口减少也要重新安排清理。
        let worked = uploaded || scene.layer_due || painting || windows.len() > scene.layers.len();
        if scene.layer_due && now >= next {
            scene.layer_frame();
            let hz = scene
                .displays
                .iter()
                .map(|(_, p)| p.hz)
                .max()
                .unwrap_or(60);
            next = now + Duration::from_secs_f64(1. / frame_rate(scene.game_first, hz) as f64);
            if let Some(resume) = scene.layer_schedule.resume {
                next = next.max(resume);
            }
        }
        fresh = pending_after_batch(fresh, canvases.len(), uploaded || lost || canvases.len() > before);
        for _ in 0..canvases.len().min(3) {
            let q = canvases.pop_front().unwrap();
            if let Some(frame) = replay.recall(&q) {
                (scene.bridge.0)(Output::Pixels(frame));
            } else if !scene.paint(&mut surface, &q) {
                canvases.push_back(q);
            } else if scene.bridge.1 && scene.layers.is_empty() {
                replay.remember(q);
            }
        }
        let now = Instant::now();
        if painting {
            last_canvas = Some(now);
            // Leave a second before retirement for a contention retry, even
            // when the trim timer starts on this very frame.
            pack_at = replay.pending().then_some(now + TRIM_AFTER - Duration::from_secs(1));
        }
        if worked {
            last_work = now;
            trim.get_or_insert(now + TRIM_AFTER);
        }
        let trimming = trim.is_some_and(|t| now >= t);
        let retiring = trimming && canvases.is_empty()
            && last_canvas.is_some_and(|t| now.saturating_duration_since(t) >= TRIM_AFTER);
        // 首次 trim 往往比最后一张面板满 5 秒略早。到期时先试一次，
        // 若别的 STA 正在压缩，只在原定回收时再试，不推迟纹理回收。
        if retiring || pack_at.is_some_and(|t| now >= t) {
            pack_at = None;
            let busy = DRAWN.lock().unwrap().is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(1));
            if !busy && scene.layers.is_empty() && !worked {
                replay.idle(&scene.g);
            }
            if retiring {
                if replay.pending() { replay = Default::default(); }
                surface = None;
                last_canvas = None;
            }
        }
        if trimming {
            let idle = !worked && scene.layers.is_empty() && last_canvas.is_none();
            if idle {
                scene.icons.clear();
                scene.cover_bmp = None;
            } else {
                scene.icons.pics_trim(&[], false);
            }
            let rested = !worked && now >= last_work + QUIET;
            // 最后一块玻璃图层关闭后，即使普通图层仍在，也能放掉这条线程的合成器。
            // 下次玻璃请求会在创建窗口前通过 prepare_glass 重新同步材质。
            if rested && scene.g.has_glass() && !check_glass(&scene.layers, &[]) {
                scene.g.enable_glass(false);
            }
            // Keep HW canvases for the first two trim intervals. Once they
            // go cold, release each STA's own brushes and textures before
            // the device-wide trim at 15s, including those held by peers.
            let again = if idle && now >= last_work + TRIM_AFTER * 2 {
                scene.g.release_idle_canvases();
                false
            } else {
                scene.g.slim()
            };
            // 静止的图层也允许进程整体回收，但保留其画布及窗口。
            give_back(&scene.g);
            trim = next_trim(now, last_work, again);
        }
        if update_windows(&scene.layers, &mut windows) {
            scene.bridge.notice(Notice::Windows(windows.clone()));
        }
        // A single event can cover all six active panel requests. Re-enter
        // the window pump before the next batch without waiting for a second
        // signal. Image retries retain their existing notification/watchdog.
        if fresh > 0 || !crate::QUEUE.with(|q| q.borrow().is_empty()) {
            continue;
        }
        let check = next_tick(&scene.layers, tick, |l| scene.layer_open(l));
        let wait = wait_ms(
            Instant::now(),
            [check, scene.layer_due.then_some(next), trim.into_iter().chain(pack_at).min()],
            more,
            scene.g.lost.get(),
        );
        // 等图片时由 NOTE_ICON 立即唤醒。仅在通知意外丢失时主动取一次队列，
        // 不把普通空闲或等待下一帧的窗口变成轮询。
        let waiting = !canvases.is_empty() && !scene.g.lost.get();
        let wait = if waiting { wait.min(64) } else { wait };
        let result = MsgWaitForMultipleObjectsEx(Some(&handles), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        if waiting && result == WAIT_TIMEOUT { more = true; }
    }
    if scene.layers.iter().any(|l| l.down) {
        interactive(false);
    }
    drop(surface);
    drop(scene);
    let _ = DestroyWindow(ctl);
    OleUninitialize();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_limits_plugin_frames_and_old_layouts_default_to_desktop() {
        let mut layout = serde_json::to_value(test_layout()).unwrap();
        layout.as_object_mut().unwrap().remove("game_first");
        let old: Layout = serde_json::from_value(layout.clone()).unwrap();
        assert!(!old.game_first);
        assert_eq!(frame_rate(old.game_first, 144), 144);
        layout["game_first"] = true.into();
        let playing: Layout = serde_json::from_value(layout).unwrap();
        assert_ne!(playing, old);
        assert_eq!(frame_rate(playing.game_first, 240), 20);
        assert_eq!(frame_rate(playing.game_first, 60), 20);
        assert_eq!(frame_rate(old.game_first, 360), 240);
    }

    #[test]
    fn direct_reader_keeps_deletes_across_full_batches_and_stops_on_disconnect() {
        let renderer = Renderer::new("p".into(), Default::default(), true, false, test_layout(), true,
            |_| unreachable!()).unwrap();
        let mail = &renderer.mail;
        {
            let mut q = mail.pending.lock().unwrap();
            for i in 0..PATCHES {
                assert!(push_patch(&mut q, Put { name: i.to_string(), ..Default::default() }));
            }
        }
        let reader = DirectSubmitter(mail.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ok = reader.submit(Put { name: "old".into(), gone: true, ..Default::default() });
            drop(reader);
            let _ = tx.send(ok);
        });
        mail.pending.lock().unwrap().patches.clear();
        mail.space.notify_all();
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let q = mail.pending.lock().unwrap();
        assert!(q.stop);
        assert_eq!(q.patches.len(), 1);
        assert!(q.patches[0].gone && q.patches[0].name == "old");
    }

    #[test]
    fn direct_panels_keep_the_complex_request_and_layout_for_the_same_thread() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut renderer = Renderer::new("p".into(), Default::default(), true, false, test_layout(), true,
            move |msg| { assert!(matches!(msg, Output::Pixels(_))); tx.send(()).unwrap(); }).unwrap();
        let request = |ticket, cmd| crate::raster::Request {
            ticket, size: [32., 32.], scale: 2., zoom: 1., ink: 0, ops: canvas::parse(cmd),
        };
        let mut invalid = request(0, "");
        invalid.size[0] = 0.;
        renderer.paint(invalid);
        renderer.submit(Put { gone: true, ..Default::default() });
        renderer.command("@layout", "bad");
        renderer.command("@cover", "current");
        let init = renderer.start.take().unwrap();
        let simple = "rect 0 0 32 32 0 #123456";
        renderer.mail.pending.lock().unwrap().canvases = vec![
            request(1, simple), request(2, "circle 16 16 8 fg"), request(3, simple),
        ];
        assert!(needs_scene(&init.bridge, &renderer.mail).is_some());
        assert_eq!(rx.try_iter().count(), 1);
        let pending = renderer.mail.pending.lock().unwrap();
        assert!(pending.layout.is_some() && pending.patches.is_empty());
        assert_eq!(pending.cover_cmd.as_deref(), Some("current"));
        assert_eq!(pending.canvases.iter().map(|q| q.ticket).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn memory_goes_back_once_after_the_whole_process_is_quiet() {
        let at = Instant::now();
        assert!(!quiet(None, at) && !quiet(Some((at, false)), at + QUIET - Duration::from_millis(1)));
        assert!(quiet(Some((at, false)), at + QUIET) && !quiet(Some((at, true)), at + QUIET * 9));
    }

    #[test]
    fn idle_scene_stops_trimming_and_last_painter_still_returns_memory() {
        let a = Instant::now();
        let b = a + QUIET - Duration::from_millis(1);
        let global = Some((b, false));
        assert_eq!(next_trim(a, a, false), Some(a + TRIM_AFTER));
        assert_eq!(next_trim(b, a, false), Some(a + QUIET));
        assert_eq!(next_trim(a + QUIET, a, false), None);
        assert!(!quiet(global, a + QUIET));
        assert_eq!(next_trim(a + QUIET, b, false), Some(a + QUIET + TRIM_AFTER));
        assert_eq!(next_trim(b + QUIET, b, false), None);
        assert!(quiet(global, b + QUIET));
        // 长时间休眠后第一次检查，尚有需缩小的画布时允许再检查一次。
        assert_eq!(next_trim(b + QUIET, b, true), Some(b + QUIET + TRIM_AFTER));
    }

    #[test]
    fn glass_starts_on_first_request_and_resyncs_on_layout_or_recovery() {
        let mut patch = Put::default();
        assert!(!check_glass(&[], &[]) && !check_glass(&[], &[patch.clone()]));
        patch.glass = Some(0.);
        assert!(check_glass(&[], &[patch.clone()]));
        let mut layers = [super::super::tests::test_layer()];
        assert!(!check_glass(&layers, &[]));
        assert!(check_glass(&layers, &[patch.clone()]));
        layers[0].glass = Some(0.);
        assert!(check_glass(&layers, &[]) && !check_glass(&layers, &[patch.clone()]));
        patch.gone = true;
        assert!(!check_glass(&[], &[patch]));
    }

    #[test]
    fn hidden_layers_wait_for_rest_but_keep_input_and_redraw_checks() {
        let mut layers = [super::super::tests::test_layer()];
        let now = Instant::now();
        let tick = now + Duration::from_millis(LOOK.into());
        let check = |layers: &[Layer]| next_tick(layers, tick, |_| true);
        assert_eq!(check(&layers), None);
        layers[0].surf.place(-9000, -9000, 8, 8);
        assert_eq!(check(&layers), Some(tick));
        layers[0].hid = Some(now);
        let rest = Some(now + Duration::from_secs(REST));
        assert_eq!(check(&layers), rest);
        layers[0].met = Some((1., 2.));
        assert_eq!(check(&layers), Some(tick));
        layers[0].met = None;
        layers[0].down = true;
        assert_eq!(check(&layers), Some(tick));
        layers[0].down = false;
        layers[0].dirty = true;
        assert_eq!(check(&layers), Some(tick));
        assert_eq!(next_tick(&layers, tick, |_| false), rest);
        layers[0].surf.place(-9000, -9000, 1, 1);
        assert_eq!(next_tick(&layers, tick, |_| false), None);
        layers[0].surf.shown.set(true);
        assert_eq!(next_tick(&layers, tick, |_| false), Some(tick));
    }

    #[test]
    fn windows_notify_on_geometry_and_identity_changes_but_not_pixel_updates() {
        let mut layers = [super::super::tests::test_layer()];
        let mut windows = vec![];
        assert!(update_windows(&layers, &mut windows));
        let name = windows[0].name.as_ptr();
        layers[0].draw.clear();
        assert!(!update_windows(&layers, &mut windows));
        assert_eq!(name, windows[0].name.as_ptr());
        layers[0].surf.scale = 2.5;
        assert!(update_windows(&layers, &mut windows));
        assert_eq!(windows[0].scale, 2.5);
        layers[0].screen = "second".into();
        assert!(update_windows(&layers, &mut windows));
        assert_eq!(windows[0].screen, "second");
        assert!(update_windows(&[], &mut windows));
        assert!(windows.is_empty() && !update_windows(&[], &mut windows));
    }

    #[test]
    fn idle_canvas_waits_for_messages_without_polling() {
        let now = Instant::now();
        let tick = now + Duration::from_millis(LOOK.into());
        let next = now + Duration::from_millis(8);
        let trim = now + TRIM_AFTER;
        assert_eq!(wait_ms(now, [None; 3], false, false), u32::MAX);
        assert_eq!(wait_ms(now, [None, None, Some(trim)], false, false), 5000);
        assert_eq!(wait_ms(now, [Some(tick), None, Some(trim)], false, false), LOOK);
        assert_eq!(wait_ms(now, [Some(tick), Some(next), Some(trim)], false, false), 8);
        assert_eq!(wait_ms(now, [None; 3], false, true), 6);
        assert_eq!(wait_ms(now, [None; 3], true, false), 1);
        let left = pending_after_batch(0, 6, true);
        assert_eq!(left, 3);
        assert_eq!(pending_after_batch(left, 6, false), 0); // all six waiting for images
        assert_eq!(pending_after_batch(0, 6, false), 0);
        assert_eq!(pending_after_batch(0, 5, true), 2); // upload wakes the entire queue
        assert_eq!(pending_after_batch(0, 7, true), 4); // one more request behind them
    }
}
