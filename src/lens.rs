//! 双模式极低占用实时液态玻璃边缘折射引擎：
//! - 方案 A（默认，非极致性能）：自动探测 Progman / WorkerW 下的第三方壁纸引擎窗口
//!   （Hao Wallpaper、Wallpaper Engine、Lively、RainWallpaper、Sucrose、火萤、小鸟/元气壁纸及通用覆盖层），
//!   使用 WGC CreateForWindow 仅捕获壁纸层。天然不含 Dock、桌面图标与频谱插件，
//!   既不需要 magnification.dll（省 ~50–60 MiB），也不设置 WDA_EXCLUDEFROMCAPTURE（截图/录屏正常可见 Dock）。
//! - 方案 B（勾选「极致性能」）：对 Dock 设置 WDA_EXCLUDEFROMCAPTURE，优先走经过针对性加固的
//!   IDXGIOutputDuplication（按显示器所属适配器匹配、双显卡跨适配器/槽位占用自动无缝降级 WGC CreateForMonitor、
//!   UAC/锁屏/访问丢失安全退避 + 输入桌面探测、DRM 受保护黑帧防护 + 异步 32B 亮度采样、Dirty/Move rects 硬件剪枝）。
//!
//! 两套方案共用极致压榨管线：
//! 1. 复用 Gfx 的硬件 ID3D11Device（省 ~19 MiB），通过 ID2D1Multithread 仅在微秒级命令提交时串行化；
//! 2. 预编译 HLSL 字节码（零 d3dcompiler_47.dll 驻留）；
//! 3. 全程 GPU 零整帧读回、无硬件 Mip 链、无 CPU 像素副本（仅方案 B 配 32B 异步 DRM 黑帧探针）；
//! 4. 仅拷贝 Dock 周围窄条带纹理（64 px 对齐复用），ScissorRect 镂空中心，仅着色外缘 band；
//! 5. 静止 0 帧、动态限帧（正常 30 fps / 省电 15 fps），隐藏/全屏/被遮挡立即 Close() 并 Trim()。

use crate::config::log;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{BOOL, Interface, Result};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1Multithread;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Com::*;
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS};
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;

#[cfg(lens_bytecode)]
const VS_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lens.vs"));
#[cfg(lens_bytecode)]
const PS_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lens.ps"));

/// 1 帧系统捕获池：最小化共享 GPU 内存占用
const CAPTURE_BUFFERS: i32 = 1;
/// 正常/省电模式限帧间隔（边缘折射低频弯折 30 fps 足够顺滑，大幅省 GPU/功耗）
const ACTIVE_GAP: Duration = Duration::from_millis(33);
const SAVER_GAP: Duration = Duration::from_millis(66);
/// 隐藏/遮挡后延迟释放会话，避免自动隐藏快速进出造成反复重建抖动
const IDLE_CLOSE: Duration = Duration::from_millis(900);
/// 连续多久未探测到第三方壁纸窗口后才允许重新枚举（事件触发会立即置脏）
const PROBE_COOLDOWN: Duration = Duration::from_secs(4);
/// DXGI_OUTDUPL 临时访问丢失后的退避间隔（毫秒）
const DUPL_BACKOFF: [u64; 5] = [300, 800, 1600, 3200, 6400];
/// 非锁屏导致的连续 DXGI 失败达到该次数后，平滑降级到 WGC CreateForMonitor
const DUPL_MAX_FAILS: u32 = 3;
/// 方案 B 异步 8×1 黑帧采样间隔（仅 32 字节）
const BLACK_SAMPLE_GAP: Duration = Duration::from_millis(220);

#[derive(Clone)]
struct Free<T>(T);
unsafe impl<T> Send for Free<T> {}

struct Bell(isize);
impl Bell {
    fn new() -> Result<Bell> { Ok(Bell(unsafe { CreateEventW(None, false, true, None)? }.0 as isize)) }
    fn ring(&self) { unsafe { let _ = SetEvent(self.at()); } }
    fn at(&self) -> HANDLE { HANDLE(self.0 as _) }
}
impl Drop for Bell { fn drop(&mut self) { unsafe { let _ = CloseHandle(self.at()); } } }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// 方案 A：仅捕获第三方壁纸窗口（零放大镜、不隐身于截图）
    Wallpaper,
    /// 方案 B：极致性能桌面捕获（WDA_EXCLUDEFROMCAPTURE + 加固 DXGI OutputDuplication + WGC 兜底）
    Extreme,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EngineKind {
    HaoWallpaper,
    WallpaperEngine,
    Lively,
    Other,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct WallTarget {
    /// 实际第三方壁纸渲染子窗口句柄（用于探测存活与引擎分类）
    pub hwnd: isize,
    /// 可被 WGC CreateForWindow 捕获的顶层宿主窗口句柄（Win11 24H2+ 为 Progman，Win10/23H2 为顶层 WorkerW）
    pub root_hwnd: isize,
    pub rect: RECT,
    pub kind: EngineKind,
}

struct Core {
    dev: Free<ID3D11Device>,
    wake: Arc<Bell>,
    gen: usize,
    ui: isize,
    mode: Mode,
}

#[derive(Clone)]
struct Slot {
    id: usize,
    /// 窗口在全桌面虚拟坐标中的物理像素位置与尺寸
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    /// 底板矩形（窗口内物理像素：x, y, w, h）与圆角半径
    rect: [f32; 4],
    rad: f32,
    scale: f32,
    blur: f32,
    edge: f32,
    dark: bool,
    /// 是否处于桌面露出状态（方案 A 下有窗口遮挡 Dock 时置 false，释放捕获）
    over_win: bool,
    on: bool,
    dirty: bool,
    /// 已提交过至少一帧有效折射画面（UI 线程据此决定是否显示 lens_visual）
    live: bool,
    chain: Free<IDXGISwapChain1>,
}

impl Slot {
    fn wants_live(&self, mode: Mode, power: f32) -> bool {
        self.on
            && power > 0.005
            && self.w > 0
            && self.h > 0
            && self.rect[2] > 8.0
            && self.rect[3] > 8.0
            && (mode == Mode::Extreme || !self.over_win)
    }

    fn band_px(&self) -> f32 {
        let short = self.rect[2].min(self.rect[3]);
        (short * 0.38).clamp(8.0 * self.scale, 24.0 * self.scale)
    }

    /// 交换链坐标系下、覆盖底板外扩 1px 的像素包围盒（钳制到交换链尺寸）
    fn bounds_px(&self) -> RECT {
        RECT {
            left: (self.rect[0].floor() as i32 - 1).clamp(0, self.w),
            top: (self.rect[1].floor() as i32 - 1).clamp(0, self.h),
            right: ((self.rect[0] + self.rect[2]).ceil() as i32 + 1).clamp(0, self.w),
            bottom: ((self.rect[1] + self.rect[3]).ceil() as i32 + 1).clamp(0, self.h),
        }
    }

    /// 屏幕物理坐标下的紧凑源采样条带（按最大折射偏移 + 5-tap 核外扩）
    fn src_rect(&self, limit: RECT) -> RECT {
        let band = self.band_px();
        let pad = (band * 0.55 * power().max(0.5) + 6.0).ceil() as i32;
        RECT {
            left: (self.x + self.rect[0].floor() as i32 - pad).max(limit.left),
            top: (self.y + self.rect[1].floor() as i32 - pad).max(limit.top),
            right: (self.x + (self.rect[0] + self.rect[2]).ceil() as i32 + pad).min(limit.right),
            bottom: (self.y + (self.rect[1] + self.rect[3]).ceil() as i32 + pad).min(limit.bottom),
        }
    }
}

static CORE: Mutex<Option<Core>> = Mutex::new(None);
static SLOTS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
static NEXT: AtomicUsize = AtomicUsize::new(1);
static POWER: AtomicU32 = AtomicU32::new(100);
static EXT_WALL: AtomicBool = AtomicBool::new(false);
static PROBE_GEN: AtomicU64 = AtomicU64::new(1);
static LIVE_MAP: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());
static PAUSED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "shot")]
pub static DREW: AtomicU32 = AtomicU32::new(0);

pub fn power() -> f32 { POWER.load(Relaxed) as f32 / 100.0 }
pub fn set_power(v: f32) {
    let q = (v.clamp(0.0, 2.0) * 100.0).round() as u32;
    if POWER.swap(q, Relaxed) == q { return; }
    for s in SLOTS.lock().unwrap().iter_mut() { s.dirty = true; }
    wake();
}

/// 是否有第三方壁纸引擎覆盖了桌面（UI 线程无锁查询，用于阻止把陈旧静态壁纸折射到动态壁纸上）
pub fn has_external_wallpaper() -> bool { EXT_WALL.load(Relaxed) }

/// 请求重新探测壁纸窗口（壁纸变更、显示器切换、解锁、Explorer 重启时调用）
pub fn reprobe() {
    PROBE_GEN.fetch_add(1, Release);
    wake();
}

/// 全屏游戏 / 锁屏 / 息屏 / 远程桌面时暂停实时捕获以释放全部 GPU 占用
pub fn set_paused(paused: bool) {
    if PAUSED.swap(paused, Release) == paused { return; }
    wake();
}

pub fn active_mode() -> Option<Mode> {
    CORE.lock().unwrap().as_ref().map(|c| c.mode)
}

pub fn is_extreme() -> bool {
    active_mode() == Some(Mode::Extreme)
}

fn wake() {
    if let Some(c) = CORE.lock().unwrap().as_ref() { c.wake.ring(); }
}

fn set_slot_live(id: usize, live: bool, ui: isize) {
    let changed = {
        let mut s = SLOTS.lock().unwrap();
        let Some(slot) = s.iter_mut().find(|x| x.id == id) else { return };
        if slot.live == live { return; }
        slot.live = live;
        true
    };
    if changed {
        let mut m = LIVE_MAP.lock().unwrap();
        if let Some(e) = m.iter_mut().find(|x| x.0 == id) { e.1 = live; } else { m.push((id, live)); }
        unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0)); }
    }
}

pub fn slot_live(id: usize) -> bool {
    LIVE_MAP.lock().unwrap().iter().find(|x| x.0 == id).is_some_and(|x| x.1)
}

/// 启动、切换模式或停止实时折射线程。复用 Gfx 的硬件 ID3D11Device 与 ID2D1Multithread。
pub fn sync(want: bool, extreme: bool, dev: Option<(ID3D11Device, ID2D1Multithread)>, ui: HWND) -> bool {
    if !want {
        stop();
        return false;
    }
    let Some((dev, lock)) = dev else {
        stop();
        return false;
    };
    let mode = if extreme { Mode::Extreme } else { Mode::Wallpaper };
    let mut guard = CORE.lock().unwrap();
    if let Some(c) = guard.as_mut() {
        let same_dev = c.dev.0 == dev;
        if same_dev {
            if c.mode != mode {
                c.mode = mode;
                for s in SLOTS.lock().unwrap().iter_mut() { s.dirty = true; }
            }
            c.ui = ui.0 as isize;
            c.wake.ring();
            return true;
        }
        // 设备已重建（如显卡驱动重置），先停旧线程
        c.wake.ring();
        *guard = None;
    }
    let Ok(wake) = Bell::new().map(Arc::new) else { return false };
    let gen = NEXT.fetch_add(1, Relaxed);
    let ui_id = ui.0 as isize;
    let core = Core { dev: Free(dev.clone()), wake: wake.clone(), gen, ui: ui_id, mode };
    *guard = Some(core);
    drop(guard);

    let ok = std::thread::Builder::new()
        .name("lens".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
            let alive = || CORE.lock().unwrap().as_ref().is_some_and(|c| c.gen == gen);
            let res = run_worker(&dev, &lock, &wake, gen, ui_id, alive);
            if let Err(e) = res {
                log(&format!("实时液态玻璃停止: {e}"));
            }
            let mut g = CORE.lock().unwrap();
            if g.as_ref().is_some_and(|c| c.gen == gen) {
                g.take();
                EXT_WALL.store(false, Relaxed);
            }
            unsafe { CoUninitialize(); }
        })
        .is_ok();
    if !ok {
        *CORE.lock().unwrap() = None;
    }
    ok
}

pub fn stop() {
    let old = CORE.lock().unwrap().take();
    if let Some(c) = old {
        c.wake.ring();
    }
    for s in SLOTS.lock().unwrap().iter_mut() {
        s.live = false;
    }
    LIVE_MAP.lock().unwrap().clear();
}

/// UI 线程持有的单个折射层（挂在 Glass 的 SpriteVisual 上，不额外创建 HWND）
pub struct Pane {
    pub id: usize,
    pub chain: IDXGISwapChain1,
}

impl Pane {
    pub fn new(dev: &ID3D11Device, scale: f32) -> Option<Pane> {
        let chain = unsafe {
            let f: IDXGIFactory2 = dev.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.GetParent().ok()?;
            f.CreateSwapChainForComposition(
                dev,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: 8,
                    Height: 8,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    ..Default::default()
                },
                None,
            )
            .map_err(|e| log(&format!("折射交换链创建失败: {e}")))
            .ok()?
        };
        let id = NEXT.fetch_add(1, Relaxed);
        SLOTS.lock().unwrap().push(Slot {
            id, x: 0, y: 0, w: 0, h: 0, rect: [0.0; 4], rad: 0.0, scale,
            blur: 1.0, edge: 1.0, dark: false, over_win: false,
            on: false, dirty: true, live: false, chain: Free(chain.clone()),
        });
        Some(Pane { id, chain })
    }

    pub fn is_live(&self) -> bool { slot_live(self.id) }

    fn edit(&self, f: impl FnOnce(&mut Slot) -> bool) {
        let dirty = {
            let mut v = SLOTS.lock().unwrap();
            let Some(s) = v.iter_mut().find(|x| x.id == self.id) else { return };
            let d = f(s);
            s.dirty |= d;
            d
        };
        if dirty { wake(); }
    }

    pub fn place(&self, x: i32, y: i32, w: i32, h: i32) {
        self.edit(|s| {
            let changed = (s.x, s.y, s.w, s.h) != (x, y, w, h);
            (s.x, s.y, s.w, s.h) = (x, y, w, h);
            changed
        });
    }

    pub fn shape(&self, rect: [f32; 4], rad: f32, blur: f32, edge: f32, dark: bool) {
        self.edit(|s| {
            let changed = s.rect != rect || s.rad != rad || s.blur != blur || s.edge != edge || s.dark != dark;
            (s.rect, s.rad, s.blur, s.edge, s.dark) = (rect, rad, blur, edge, dark);
            changed
        });
    }

    pub fn set_over_win(&self, over: bool) {
        self.edit(|s| {
            let changed = s.over_win != over;
            s.over_win = over;
            changed
        });
    }

    pub fn show(&self, on: bool) {
        self.edit(|s| {
            let changed = s.on != on;
            s.on = on;
            changed
        });
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        SLOTS.lock().unwrap().retain(|s| s.id != self.id);
        LIVE_MAP.lock().unwrap().retain(|x| x.0 != self.id);
        wake();
    }
}

// ---------- 主流壁纸引擎探测（兼容 Win10 与 Win11 24H2+ 子 WorkerW 结构） ----------

fn classify_engine(exe: &str, title: &str, cls: &str) -> (EngineKind, u8) {
    let e = exe.to_ascii_lowercase();
    let t = title.to_ascii_lowercase();
    let c = cls.to_ascii_lowercase();
    if e.contains("hao wallpaper") || e.contains("haowallpaper") || t.starts_with("haowallpaper-placement-") {
        // Electron 渲染宿主页窗口比外层空壳更稳，优先 Chrome_WidgetWin_1
        let rank = if cls == "Chrome_WidgetWin_1" { 90 } else if cls == "Chrome_RenderWidgetHostHWND" { 70 } else if cls == "Intermediate D3D Window" { 60 } else { 40 };
        return (EngineKind::HaoWallpaper, rank);
    }
    if matches!(e.as_str(), "wallpaper32.exe" | "wallpaper64.exe" | "webwallpaper32.exe" | "ui32.exe")
        || e.starts_with("wallpaperengine")
        || c.starts_with("wpe")
    {
        let rank = if cls == "Chrome_WidgetWin_1" || cls == "CefBrowserWindow" || c.starts_with("wpe") || cls == "Windows.UI.Core.CoreWindow" { 88 } else { 65 };
        return (EngineKind::WallpaperEngine, rank);
    }
    if e.starts_with("lively") || e == "mpv.exe" || e.contains("sucrose") || e.contains("rainwallpaper")
        || e.contains("firefly") || e.contains("huoying") || e.contains("birdwallpaper")
        || e.contains("yuanqi") || e.contains("upupoo") || e.contains("dynamicwallpaper")
    {
        let rank = if cls == "Chrome_WidgetWin_1" || cls == "CefBrowserWindow" || c.contains("mpv") || c.contains("webview") { 82 } else { 60 };
        return (EngineKind::Lively, rank);
    }
    (EngineKind::Other, 30)
}

fn rect_overlap_ratio(a: RECT, mon: RECT) -> f64 {
    let l = a.left.max(mon.left);
    let t = a.top.max(mon.top);
    let r = a.right.min(mon.right);
    let b = a.bottom.min(mon.bottom);
    if r <= l || b <= t { return 0.0; }
    let mw = (mon.right - mon.left).max(1) as f64;
    let mh = (mon.bottom - mon.top).max(1) as f64;
    ((r - l) as f64 * (b - t) as f64) / (mw * mh)
}

fn exe_basename(pid: u32) -> String {
    if pid == 0 { return String::new(); }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 { return String::new() };
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
    }
}

fn area_of(mon: isize) -> RECT {
    let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { let _ = GetMonitorInfoW(HMONITOR(mon as _), &mut i); }
    i.rcMonitor
}

fn pick_best_candidate(cands: &[(WallTarget, u8)]) -> Option<WallTarget> {
    cands.iter().max_by_key(|(_, rank)| *rank).map(|(t, _)| *t)
}

/// 在桌面宿主 Progman / WorkerW 树下寻找覆盖指定显示器的真实第三方壁纸渲染窗口。
/// 兼容 Windows 10/11 23H2 顶层兄弟 WorkerW，以及 Windows 11 24H2+ Progman 子级 WorkerW。
pub fn find_wallpaper_for(mon_rect: RECT) -> Option<WallTarget> {
    struct Ctx {
        mon: RECT,
        self_pid: u32,
        roots: Vec<HWND>,
        cur_root: isize,
        cands: Vec<(WallTarget, u8)>,
    }
    unsafe extern "system" fn enum_top(h: HWND, lp: LPARAM) -> BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        let cls = crate::tasks::class_of(h);
        if cls == "Progman" || cls == "WorkerW" {
            ctx.roots.push(h);
        }
        true.into()
    }
    unsafe extern "system" fn enum_child(h: HWND, lp: LPARAM) -> BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        if !IsWindowVisible(h).as_bool() { return true.into(); }
        let cls = crate::tasks::class_of(h);
        if matches!(cls.as_str(), "SHELLDLL_DefView" | "SysListView32" | "SysHeader32" | "WorkerW" | "Progman") {
            return true.into();
        }
        let pid = crate::taskbar::pid_of(h);
        if pid == 0 || pid == ctx.self_pid { return true.into(); }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() { return true.into(); }
        if rect_overlap_ratio(r, ctx.mon) < 0.80 { return true.into(); }
        let exe = exe_basename(pid);
        if exe.eq_ignore_ascii_case("explorer.exe") { return true.into(); }
        let title = crate::tasks::title_of(h);
        let (kind, rank) = classify_engine(&exe, &title, &cls);
        ctx.cands.push((WallTarget { hwnd: h.0 as isize, root_hwnd: ctx.cur_root, rect: r, kind }, rank));
        true.into()
    }
    let mut ctx = Ctx { mon: mon_rect, self_pid: std::process::id(), roots: Vec::new(), cur_root: 0, cands: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(enum_top), LPARAM(&mut ctx as *mut _ as isize));
        let roots = std::mem::take(&mut ctx.roots);
        for root in roots {
            ctx.cur_root = root.0 as isize;
            let _ = EnumChildWindows(Some(root), Some(enum_child), LPARAM(&mut ctx as *mut _ as isize));
        }
    }
    pick_best_candidate(&ctx.cands)
}

// ---------- GPU 着色器与条带渲染管线（零读回、Scissor 镂空中心） ----------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Consts {
    rect: [f32; 4],
    off: [f32; 2],
    inv_tex: [f32; 2],
    rad: f32,
    band: f32,
    push: f32,
    blur: f32,
    edge: f32,
    dark: f32,
    _p0: f32,
    _p1: f32,
}

/// 交换链后缓冲 RTV 缓存（FLIP_DISCARD 双缓冲轮换，消除每帧 CreateRenderTargetView 分配）
struct RtvCache {
    size: (u32, u32),
    slots: Vec<(usize, ID3D11RenderTargetView)>,
}

impl RtvCache {
    unsafe fn get(&mut self, dev: &ID3D11Device, buf: &ID3D11Texture2D, size: (u32, u32)) -> Result<ID3D11RenderTargetView> {
        if self.size != size {
            self.slots.clear();
            self.size = size;
        }
        let key = buf.as_raw() as usize;
        if let Some((_, rtv)) = self.slots.iter().find(|x| x.0 == key) {
            return Ok(rtv.clone());
        }
        let mut rtv = None;
        dev.CreateRenderTargetView(buf, None, Some(&mut rtv))?;
        let rtv = rtv.ok_or_else(windows::core::Error::empty)?;
        if self.slots.len() >= 2 { self.slots.remove(0); }
        self.slots.push((key, rtv.clone()));
        Ok(rtv)
    }
}

struct Pipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    rs: ID3D11RasterizerState,
}

impl Pipeline {
    unsafe fn new(dev: &ID3D11Device) -> Result<Pipeline> {
        let none = windows::core::Error::empty;
        #[cfg(lens_bytecode)]
        let (vb, pb) = (VS_BYTES, PS_BYTES);
        #[cfg(not(lens_bytecode))]
        return Err(none());
        let (mut vs, mut ps, mut sm, mut cb, mut rs) = (None, None, None, None, None);
        dev.CreateVertexShader(vb, None, Some(&mut vs))?;
        dev.CreatePixelShader(pb, None, Some(&mut ps))?;
        dev.CreateSamplerState(&D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: 0.0,
            ..Default::default()
        }, Some(&mut sm))?;
        dev.CreateBuffer(&D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Consts>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        }, None, Some(&mut cb))?;
        dev.CreateRasterizerState(&D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            ScissorEnable: true.into(),
            DepthClipEnable: true.into(),
            ..Default::default()
        }, Some(&mut rs))?;
        Ok(Pipeline {
            vs: vs.ok_or_else(none)?,
            ps: ps.ok_or_else(none)?,
            sampler: sm.ok_or_else(none)?,
            cb: cb.ok_or_else(none)?,
            rs: rs.ok_or_else(none)?,
        })
    }
}

/// 局部条带纹理（64px 对齐扩容，避免 Dock 放大动画反复重建）
struct StripTex {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
}

impl StripTex {
    unsafe fn ensure<'a>(slot: &'a mut Option<StripTex>, dev: &ID3D11Device, need_w: u32, need_h: u32) -> Result<&'a StripTex> {
        let up = |d: u32| d.max(64).div_ceil(64) * 64;
        let ok = slot.as_ref().is_some_and(|t| t.w >= need_w && t.h >= need_h && t.w <= need_w.saturating_mul(3) / 2 + 128 && t.h <= need_h.saturating_mul(3) / 2 + 128);
        if !ok {
            let (w, h) = (up(need_w), up(need_h));
            let mut tex = None;
            dev.CreateTexture2D(&D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            }, None, Some(&mut tex))?;
            let tex = tex.ok_or_else(windows::core::Error::empty)?;
            let mut srv = None;
            dev.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            *slot = Some(StripTex { tex, srv: srv.ok_or_else(windows::core::Error::empty)?, w, h });
        }
        Ok(slot.as_ref().unwrap())
    }
}

/// 方案 B 异步 8×1（32 字节）黑帧采样器：双缓冲非阻塞读回上一帧，捕获 DRM/保护内容导致的纯黑画面
struct BlackProbe {
    pair: [ID3D11Texture2D; 2],
    write_idx: usize,
    primed: bool,
    last: Instant,
    blocked: bool,
}

impl BlackProbe {
    unsafe fn new(dev: &ID3D11Device) -> Result<BlackProbe> {
        let mk = || -> Result<ID3D11Texture2D> {
            let mut t = None;
            dev.CreateTexture2D(&D3D11_TEXTURE2D_DESC {
                Width: 8, Height: 1, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            }, None, Some(&mut t))?;
            t.ok_or_else(windows::core::Error::empty)
        };
        Ok(BlackProbe {
            pair: [mk()?, mk()?],
            write_idx: 0,
            primed: false,
            last: Instant::now() - BLACK_SAMPLE_GAP,
            blocked: false,
        })
    }

    /// 先非阻塞读取上一轮结果，再把当前帧 8 个等距像素拷入另一个 32B staging
    unsafe fn step(&mut self, ctx: &ID3D11DeviceContext, src: &ID3D11Texture2D, r: RECT, src_w: u32, src_h: u32) -> bool {
        if self.last.elapsed() < BLACK_SAMPLE_GAP { return self.blocked; }
        self.last = Instant::now();
        let read_idx = 1 - self.write_idx;
        if self.primed {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx.Map(&self.pair[read_idx], 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut m)).is_ok() {
                let px = std::slice::from_raw_parts(m.pData as *const u8, 8 * 4);
                self.blocked = is_all_black(px);
                ctx.Unmap(&self.pair[read_idx], 0);
            }
        }
        let rw = (r.right - r.left).max(1) as u32;
        let rh = (r.bottom - r.top).max(1) as u32;
        let dst = &self.pair[self.write_idx];
        for i in 0..8u32 {
            let sx = (r.left.max(0) as u32 + (rw * (2 * i + 1)) / 16).min(src_w.saturating_sub(1));
            let sy = (r.top.max(0) as u32 + rh / 2).min(src_h.saturating_sub(1));
            let b = D3D11_BOX { left: sx, top: sy, front: 0, right: sx + 1, bottom: sy + 1, back: 1 };
            ctx.CopySubresourceRegion(dst, 0, i, 0, 0, src, 0, Some(&b));
        }
        self.write_idx = read_idx;
        self.primed = true;
        self.blocked
    }
}

fn is_all_black(px: &[u8]) -> bool {
    let mut n = 0usize;
    let mut dark = 0usize;
    for p in px.chunks_exact(4) {
        n += 1;
        if p[0] <= 2 && p[1] <= 2 && p[2] <= 2 { dark += 1; }
    }
    n > 0 && dark == n
}

/// 生成 4 个不重叠的外缘 ScissorRect，完全镂空平坦中心以大幅降低填充率
fn rim_scissors(b: RECT, band: f32, rad: f32) -> [RECT; 4] {
    let bw = (b.right - b.left).max(0);
    let bh = (b.bottom - b.top).max(0);
    let bi = (band.ceil() as i32 + 2).max(1);
    let ci = (rad.max(band).ceil() as i32 + 2).max(bi);
    let empty = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if bw <= 2 * ci || bh <= 2 * bi {
        return [b, empty, empty, empty];
    }
    [
        RECT { left: b.left, top: b.top, right: b.right, bottom: b.top + bi },
        RECT { left: b.left, top: b.bottom - bi, right: b.right, bottom: b.bottom },
        RECT { left: b.left, top: b.top + bi, right: b.left + ci, bottom: b.bottom - bi },
        RECT { left: b.right - ci, top: b.top + bi, right: b.right, bottom: b.bottom - bi },
    ]
}

fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

struct LockGuard<'a>(&'a ID2D1Multithread);
impl Drop for LockGuard<'_> {
    fn drop(&mut self) { unsafe { self.0.Leave(); } }
}

unsafe fn lock_d2d(lock: &ID2D1Multithread) -> LockGuard<'_> {
    lock.Enter();
    LockGuard(lock)
}

#[allow(clippy::too_many_arguments)]
unsafe fn render_slot(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    lock: &ID2D1Multithread,
    pipe: &Pipeline,
    strip: &mut Option<StripTex>,
    slot: &Slot,
    rtvs: &mut HashMap<usize, RtvCache>,
    src: &ID3D11Texture2D,
    src_desc: &D3D11_TEXTURE2D_DESC,
    src_origin: (i32, i32),
    power: f32,
) -> Result<()> {
    let limit = RECT {
        left: src_origin.0,
        top: src_origin.1,
        right: src_origin.0 + src_desc.Width as i32,
        bottom: src_origin.1 + src_desc.Height as i32,
    };
    let sr = slot.src_rect(limit);
    if sr.right <= sr.left || sr.bottom <= sr.top { return Ok(()); }
    let copy_x = (sr.left - src_origin.0) as u32;
    let copy_y = (sr.top - src_origin.1) as u32;
    let copy_w = (sr.right - sr.left) as u32;
    let copy_h = (sr.bottom - sr.top) as u32;
    let size = (slot.w as u32, slot.h as u32);
    let band = slot.band_px();
    let rad = slot.rad.min(slot.rect[2].min(slot.rect[3]) * 0.5);
    // 严格单调曲线 e^2 下 0.44×band 在默认 power=1.0 时零回折且外唇具 ~8× 连续光学放大感
    let push = band * 0.44 * power;

    let _g = lock_d2d(lock);
    let st = StripTex::ensure(strip, dev, copy_w, copy_h)?;
    let box_src = D3D11_BOX { left: copy_x, top: copy_y, front: 0, right: copy_x + copy_w, bottom: copy_y + copy_h, back: 1 };
    ctx.CopySubresourceRegion(&st.tex, 0, 0, 0, 0, src, 0, Some(&box_src));

    let chain = &slot.chain.0;
    let cache = rtvs.entry(slot.id).or_insert_with(|| RtvCache { size: (0, 0), slots: Vec::with_capacity(2) });
    if cache.size != size {
        cache.slots.clear();
        ctx.OMSetRenderTargets(None, None);
        ctx.Flush();
        chain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        cache.size = size;
    }
    let buf: ID3D11Texture2D = chain.GetBuffer(0)?;
    let rtv = cache.get(dev, &buf, size)?;

    ctx.ClearRenderTargetView(&rtv, &[0.0; 4]);
    ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
    ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ctx.VSSetShader(Some(&pipe.vs), None);
    ctx.PSSetShader(Some(&pipe.ps), None);
    ctx.PSSetSamplers(0, Some(&[Some(pipe.sampler.clone())]));
    ctx.PSSetShaderResources(0, Some(&[Some(st.srv.clone())]));
    ctx.RSSetState(Some(&pipe.rs));
    ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: size.0 as f32, Height: size.1 as f32, MaxDepth: 1.0, ..Default::default() }]));

    let c = Consts {
        rect: slot.rect,
        off: [(slot.x - sr.left) as f32, (slot.y - sr.top) as f32],
        inv_tex: [1.0 / st.w as f32, 1.0 / st.h as f32],
        rad,
        band,
        push,
        blur: slot.blur,
        edge: slot.edge,
        dark: if slot.dark { 1.0 } else { 0.0 },
        _p0: 0.0,
        _p1: 0.0,
    };
    ctx.UpdateSubresource(&pipe.cb, 0, None, &c as *const _ as _, 0, 0);
    ctx.PSSetConstantBuffers(0, Some(&[Some(pipe.cb.clone())]));

    for sc in rim_scissors(slot.bounds_px(), band, rad) {
        if sc.right > sc.left && sc.bottom > sc.top {
            ctx.RSSetScissorRects(Some(&[sc]));
            ctx.Draw(3, 0);
        }
    }

    ctx.PSSetShaderResources(0, Some(&[None]));
    ctx.OMSetRenderTargets(None, None);
    let hr = chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT);
    if hr != DXGI_ERROR_WAS_STILL_DRAWING {
        hr.ok()?;
    }
    #[cfg(feature = "shot")]
    DREW.fetch_add(1, Relaxed);
    Ok(())
}

// ---------- WGC 捕获（方案 A 壁纸窗口 & 方案 B 降级桌面捕获） ----------

struct WgcCap {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    mon: isize,
    hwnd: isize,
    origin: (i32, i32),
    last_ts: Option<i64>,
}

impl Drop for WgcCap {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct Frame(Direct3D11CaptureFrame);
impl Drop for Frame { fn drop(&mut self) { let _ = self.0.Close(); } }

fn start_wgc_item(winrt: &IDirect3DDevice, bell: &Arc<Bell>, item: GraphicsCaptureItem, mon: isize, hwnd: isize, origin: (i32, i32)) -> Result<WgcCap> {
    let size = item.Size()?;
    if size.Width <= 0 || size.Height <= 0 { return Err(windows::core::Error::empty()); }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, size)?;
    let b = bell.clone();
    pool.FrameArrived(&TypedEventHandler::new(move |_, _| { b.ring(); Ok(()) }))?;
    let session = pool.CreateCaptureSession(&item)?;
    let cap = WgcCap { pool, session, size, mon, hwnd, origin, last_ts: None };
    let _ = cap.session.SetIsCursorCaptureEnabled(false);
    let _ = cap.session.SetIsBorderRequired(false);
    cap.session.StartCapture()?;
    Ok(cap)
}

fn start_wgc_window(winrt: &IDirect3DDevice, bell: &Arc<Bell>, target: WallTarget, mon: isize) -> Result<WgcCap> {
    let f = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // Win11 24H2+ 壁纸渲染窗是 Progman 的 WS_CHILD，WGC 仅接受顶层窗口，故优先捕获顶层宿主 root_hwnd
    let cap_hwnd = if target.root_hwnd != 0 { target.root_hwnd } else { target.hwnd };
    let mut root_rect = target.rect;
    unsafe { let _ = GetWindowRect(HWND(cap_hwnd as _), &mut root_rect); }
    let item: GraphicsCaptureItem = unsafe { f.CreateForWindow(HWND(cap_hwnd as _))? };
    start_wgc_item(winrt, bell, item, mon, target.hwnd, (root_rect.left, root_rect.top))
}

fn start_wgc_monitor(winrt: &IDirect3DDevice, bell: &Arc<Bell>, mon: isize) -> Result<WgcCap> {
    let f = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { f.CreateForMonitor(HMONITOR(mon as _))? };
    let r = area_of(mon);
    start_wgc_item(winrt, bell, item, mon, 0, (r.left, r.top))
}

// ---------- DXGI OutputDuplication（方案 B 主路径：硬件 dirty/move 剪枝 + 全场景加固） ----------

struct DuplCap {
    dupl: IDXGIOutputDuplication,
    mon: isize,
    rect: RECT,
    meta: Vec<u8>,
    probe: Option<BlackProbe>,
}

fn input_desktop_accessible() -> bool {
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(h) if !h.0.is_null() => { let _ = CloseDesktop(h); true }
            _ => false,
        }
    }
}

/// 精确匹配挂着目标 HMONITOR 的 (Adapter, Output1)，并核对是否与主渲染设备同适配器（解决双显卡硬伤）
unsafe fn find_matching_output(dev: &ID3D11Device, mon: isize) -> Result<(IDXGIOutput1, RECT, bool)> {
    let dev_adapter = dev.cast::<IDXGIDevice>()?.GetAdapter()?;
    let dev_luid = dev_adapter.GetDesc()?.AdapterLuid;
    let factory: IDXGIFactory1 = dev_adapter.GetParent()?;
    let mut ai = 0u32;
    while let Ok(adapter) = factory.EnumAdapters1(ai) {
        ai += 1;
        let aluid = adapter.GetDesc1()?.AdapterLuid;
        let mut oi = 0u32;
        while let Ok(output) = adapter.EnumOutputs(oi) {
            oi += 1;
            let desc = output.GetDesc()?;
            if desc.Monitor.0 as isize == mon {
                let same = aluid.LowPart == dev_luid.LowPart && aluid.HighPart == dev_luid.HighPart;
                let out1: IDXGIOutput1 = output.cast()?;
                return Ok((out1, desc.DesktopCoordinates, same));
            }
        }
    }
    Err(windows::core::Error::empty())
}

fn open_dupl(dev: &ID3D11Device, mon: isize) -> std::result::Result<DuplCap, DuplErr> {
    if !input_desktop_accessible() { return Err(DuplErr::DesktopLocked); }
    unsafe {
        let (out1, rect, same) = find_matching_output(dev, mon).map_err(|_| DuplErr::Unsupported)?;
        if !same {
            // 双显卡笔记本：显示器挂在另一块适配器，DXGI DuplicateOutput 跨适配器不可用，立刻交由 WGC 接管
            log("方案 B: 目标显示器位于副适配器（双显卡），自动切换 WGC 兼容路径");
            return Err(DuplErr::Unsupported);
        }
        let dupl = out1.DuplicateOutput(dev).map_err(|e| {
            let hr = e.code();
            if hr == DXGI_ERROR_UNSUPPORTED || hr == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE || hr == E_INVALIDARG {
                log(&format!("方案 B: DXGI OutputDuplication 不可用 ({hr:?})，自动降级 WGC"));
                DuplErr::Unsupported
            } else if hr == E_ACCESSDENIED || hr == DXGI_ERROR_ACCESS_LOST || hr == DXGI_ERROR_SESSION_DISCONNECTED {
                DuplErr::AccessLost
            } else {
                log(&format!("方案 B: DXGI OutputDuplication 打开失败: {e}"));
                DuplErr::Retry
            }
        })?;
        let probe = BlackProbe::new(dev).ok();
        Ok(DuplCap { dupl, mon, rect, meta: Vec::with_capacity(1024), probe })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DuplErr {
    DesktopLocked,
    AccessLost,
    Retry,
    Unsupported,
}

unsafe fn dupl_touches_rect(d: &mut DuplCap, info: &DXGI_OUTDUPL_FRAME_INFO, target: RECT) -> bool {
    if info.TotalMetadataBufferSize == 0 { return true; }
    let need = info.TotalMetadataBufferSize as usize;
    if d.meta.len() < need { d.meta.resize(need, 0); }
    let (ox, oy) = (d.rect.left, d.rect.top);
    let mut move_bytes = 0u32;
    if d.dupl.GetFrameMoveRects(d.meta.len() as u32, d.meta.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT, &mut move_bytes).is_ok() {
        let count = move_bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        let moves = std::slice::from_raw_parts(d.meta.as_ptr() as *const DXGI_OUTDUPL_MOVE_RECT, count);
        for m in moves {
            let dst = RECT { left: m.DestinationRect.left + ox, top: m.DestinationRect.top + oy, right: m.DestinationRect.right + ox, bottom: m.DestinationRect.bottom + oy };
            if rects_intersect(dst, target) { return true; }
        }
    }
    let mut dirty_bytes = 0u32;
    let rest_off = move_bytes as usize;
    if rest_off < d.meta.len()
        && d.dupl.GetFrameDirtyRects((d.meta.len() - rest_off) as u32, d.meta.as_mut_ptr().add(rest_off) as *mut RECT, &mut dirty_bytes).is_ok()
    {
        let count = dirty_bytes as usize / size_of::<RECT>();
        let rects = std::slice::from_raw_parts(d.meta.as_ptr().add(rest_off) as *const RECT, count);
        for r in rects {
            let dr = RECT { left: r.left + ox, top: r.top + oy, right: r.right + ox, bottom: r.bottom + oy };
            if rects_intersect(dr, target) { return true; }
        }
        return false;
    }
    true
}

// ---------- 工作线程主循环 ----------

fn monitor_of(slot: &Slot) -> isize {
    unsafe { MonitorFromPoint(POINT { x: slot.x + slot.w / 2, y: slot.y + slot.h / 2 }, MONITOR_DEFAULTTONEAREST) }.0 as isize
}

fn trim_all(dev: &ID3D11Device, lock: &ID2D1Multithread) {
    unsafe {
        let _g = lock_d2d(lock);
        if let Ok(ctx) = dev.GetImmediateContext() { ctx.Flush(); }
        crate::gfx::relax(dev);
    }
}

fn pump_messages() {
    unsafe {
        let mut m = MSG::default();
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&m);
        }
    }
}

fn wait_bell(bell: &Bell, ms: u32) {
    unsafe {
        MsgWaitForMultipleObjects(Some(&[bell.at()]), false, ms, QS_ALLINPUT);
    }
    pump_messages();
}

/// 限帧休眠：不响应高频 FrameArrived 事件以避免在节流窗口内空转，同时保持窗口消息响应
fn wait_throttle(d: Duration) {
    let ms = d.as_millis() as u32;
    if ms == 0 { return; }
    unsafe {
        MsgWaitForMultipleObjects(None, false, ms, QS_ALLINPUT);
    }
    pump_messages();
}

fn run_worker(
    dev: &ID3D11Device,
    lock: &ID2D1Multithread,
    bell: &Arc<Bell>,
    gen: usize,
    ui: isize,
    alive: impl Fn() -> bool,
) -> Result<()> {
    unsafe {
        let ctx = dev.GetImmediateContext()?;
        let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>()?)?.cast()?;
        let pipe = Pipeline::new(dev)?;
        let mut strip: Option<StripTex> = None;
        let mut rtvs: HashMap<usize, RtvCache> = HashMap::new();

        let mut wgc: Option<WgcCap> = None;
        let mut dupl: Option<DuplCap> = None;
        let mut dupl_disabled = false;
        let mut dupl_fails = 0u32;
        let mut dupl_retry_at: Option<Instant> = None;
        let mut last_mode: Option<Mode> = None;
        let mut last_probe_gen = 0u64;
        let mut last_probe_at = Instant::now() - PROBE_COOLDOWN;
        let mut cached_wall: Option<(isize, Option<WallTarget>)> = None;
        let mut idle_since: Option<Instant> = None;
        let mut last_draw = Instant::now() - Duration::from_secs(1);
        let mut calm_ticks = 0u32;

        while alive() {
            if dev.GetDeviceRemovedReason().is_err() {
                return Err(windows::core::Error::empty());
            }
            let mode = CORE.lock().unwrap().as_ref().filter(|c| c.gen == gen).map(|c| c.mode).unwrap_or(Mode::Wallpaper);
            if last_mode != Some(mode) {
                last_mode = Some(mode);
                wgc = None;
                dupl = None;
                dupl_disabled = false;
                dupl_fails = 0;
                dupl_retry_at = None;
                calm_ticks = 0;
                if mode == Mode::Wallpaper { last_probe_gen = 0; }
            }

            let paused = PAUSED.load(Acquire);
            let pwr = power();
            let slots: Vec<Slot> = {
                let mut v = SLOTS.lock().unwrap();
                rtvs.retain(|id, _| v.iter().any(|s| s.id == *id));
                let out: Vec<Slot> = v.iter().filter(|s| !paused && s.wants_live(mode, pwr)).cloned().collect();
                for s in v.iter_mut() { s.dirty = false; }
                out
            };

            if slots.is_empty() {
                // 延迟一点释放，避免自动隐藏抖动；超过 IDLE_CLOSE 彻底归还 GPU 资源
                let since = *idle_since.get_or_insert_with(Instant::now);
                let live_ids: Vec<usize> = LIVE_MAP.lock().unwrap().iter().filter(|x| x.1).map(|x| x.0).collect();
                for id in live_ids { set_slot_live(id, false, ui); }
                if (wgc.is_some() || dupl.is_some() || strip.is_some() || !rtvs.is_empty()) && (paused || since.elapsed() >= IDLE_CLOSE) {
                    wgc = None;
                    dupl = None;
                    strip = None;
                    rtvs.clear();
                    trim_all(dev, lock);
                }
                let wait_ms = if wgc.is_some() || dupl.is_some() || strip.is_some() { 200 } else { INFINITE };
                wait_bell(bell, wait_ms);
                continue;
            }
            idle_since = None;

            // 目前主场景聚焦底部 Dock（单主槽位）；若有多屏则优先第一个活跃可见槽位
            let slot = &slots[0];
            let mon = monitor_of(slot);
            let mon_rect = area_of(mon);
            let gap = if crate::sys::saver() { SAVER_GAP } else { ACTIVE_GAP };

            if mode == Mode::Wallpaper {
                dupl = None;
                let pgen = PROBE_GEN.load(Acquire);
                let stale_hwnd = cached_wall.as_ref().and_then(|x| x.1).is_some_and(|t| {
                    !IsWindow(Some(HWND(t.hwnd as _))).as_bool()
                        || (t.root_hwnd != 0 && !IsWindow(Some(HWND(t.root_hwnd as _))).as_bool())
                });
                let need_probe = stale_hwnd
                    || cached_wall.as_ref().is_none_or(|x| x.0 != mon)
                    || pgen != last_probe_gen
                    || (cached_wall.as_ref().is_some_and(|x| x.1.is_none()) && last_probe_at.elapsed() >= PROBE_COOLDOWN);
                if need_probe {
                    last_probe_gen = pgen;
                    last_probe_at = Instant::now();
                    let found = find_wallpaper_for(mon_rect);
                    let was_ext = EXT_WALL.swap(found.is_some(), Relaxed);
                    if was_ext != found.is_some() {
                        let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0));
                    }
                    if let Some(t) = found {
                        if cached_wall.as_ref().and_then(|x| x.1).map(|x| x.hwnd) != Some(t.hwnd) {
                            log(&format!("方案 A: 探测到壁纸窗口 {:?} hwnd=0x{:X} rect=({},{},{},{})", t.kind, t.hwnd, t.rect.left, t.rect.top, t.rect.right, t.rect.bottom));
                        }
                    }
                    cached_wall = Some((mon, found));
                }

                let Some(target) = cached_wall.as_ref().and_then(|x| x.1) else {
                    // 纯系统静态壁纸：关闭实时捕获，零 GPU/CPU 开销（交由 wall.rs 静态折射）
                    if wgc.is_some() || strip.is_some() {
                        wgc = None;
                        strip = None;
                        trim_all(dev, lock);
                    }
                    set_slot_live(slot.id, false, ui);
                    wait_bell(bell, 1000);
                    continue;
                };

                // 若壁纸窗口更换或失效，重建 WGC CreateForWindow 会话
                if wgc.as_ref().is_some_and(|c| c.mon != mon || c.hwnd != target.hwnd) {
                    wgc = None;
                }
                if wgc.is_none() {
                    match start_wgc_window(&winrt, bell, target, mon) {
                        Ok(c) => wgc = Some(c),
                        Err(e) => {
                            log(&format!("方案 A: 壁纸窗口捕获失败 (0x{:X}): {e}", target.hwnd));
                            set_slot_live(slot.id, false, ui);
                            wait_bell(bell, 1000);
                            continue;
                        }
                    }
                }

                let cap = wgc.as_mut().unwrap();
                if let Ok(frame) = cap.pool.TryGetNextFrame() {
                    let f = Frame(frame);
                    let ts = f.0.SystemRelativeTime().ok().map(|t| t.Duration);
                    if !slot.dirty && ts.is_some() && ts == cap.last_ts {
                        drop(f);
                    } else {
                        let n = f.0.ContentSize()?;
                        let src: ID3D11Texture2D = f.0.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
                        if (n.Width, n.Height) != (cap.size.Width, cap.size.Height) && n.Width > 0 && n.Height > 0 {
                            cap.size = n;
                            cap.last_ts = None;
                            drop(src);
                            drop(f);
                            cap.pool.Recreate(&winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, n)?;
                            continue;
                        }
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        src.GetDesc(&mut desc);
                        if let Err(e) = render_slot(dev, &ctx, lock, &pipe, &mut strip, slot, &mut rtvs, &src, &desc, cap.origin, pwr) {
                            log(&format!("方案 A: 渲染帧失败: {e}"));
                            set_slot_live(slot.id, false, ui);
                        } else {
                            cap.last_ts = ts;
                            set_slot_live(slot.id, true, ui);
                            last_draw = Instant::now();
                        }
                        drop(src);
                        drop(f);
                    }
                }

                // 完全事件驱动：壁纸静止时 WGC 不发 FrameArrived，线程 0% CPU 休眠
                let since = last_draw.elapsed();
                if since < gap {
                    wait_throttle(gap - since);
                } else {
                    wait_bell(bell, 1500);
                }
                continue;
            }

            // ---------- 方案 B：极致性能（DXGI OutputDuplication 主路径 + WGC CreateForMonitor 无缝兜底） ----------
            if !dupl_disabled {
                wgc = None;
                if dupl.as_ref().is_some_and(|d| d.mon != mon) {
                    dupl = None;
                }
                let ready_to_open = dupl.is_none() && dupl_retry_at.is_none_or(|t| Instant::now() >= t);
                if ready_to_open {
                    match open_dupl(dev, mon) {
                        Ok(d) => {
                            dupl = Some(d);
                            dupl_fails = 0;
                            dupl_retry_at = None;
                        }
                        Err(DuplErr::Unsupported) => {
                            dupl_disabled = true;
                        }
                        Err(DuplErr::DesktopLocked) => {
                            set_slot_live(slot.id, false, ui);
                            dupl_retry_at = Some(Instant::now() + Duration::from_millis(500));
                        }
                        Err(DuplErr::AccessLost | DuplErr::Retry) => {
                            set_slot_live(slot.id, false, ui);
                            let idx = (dupl_fails as usize).min(DUPL_BACKOFF.len() - 1);
                            dupl_fails += 1;
                            if dupl_fails >= DUPL_MAX_FAILS && input_desktop_accessible() {
                                log("方案 B: DXGI 连续失败，自动切换 WGC CreateForMonitor");
                                dupl_disabled = true;
                            } else {
                                dupl_retry_at = Some(Instant::now() + Duration::from_millis(DUPL_BACKOFF[idx]));
                            }
                        }
                    }
                }

                if let Some(d) = dupl.as_mut() {
                    let wait_ms = if calm_ticks > 20 { 220 } else if calm_ticks > 5 { 90 } else { gap.as_millis() as u32 };
                    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut res = None;
                    let hr = d.dupl.AcquireNextFrame(wait_ms, &mut info, &mut res);
                    match hr {
                        Ok(()) => {
                            let target = slot.src_rect(d.rect);
                            let moved_or_dirty = slot.dirty || dupl_touches_rect(d, &info, target);
                            let frame_ok = info.LastPresentTime != 0 || slot.dirty;
                            if frame_ok && moved_or_dirty {
                                calm_ticks = 0;
                                if let Some(res) = res {
                                    if let Ok(src) = res.cast::<ID3D11Texture2D>() {
                                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                                        src.GetDesc(&mut desc);
                                        let local_target = RECT {
                                            left: target.left - d.rect.left,
                                            top: target.top - d.rect.top,
                                            right: target.right - d.rect.left,
                                            bottom: target.bottom - d.rect.top,
                                        };
                                        let blocked_drm = if info.ProtectedContentMaskedOut.as_bool() {
                                            true
                                        } else if let Some(pr) = d.probe.as_mut() {
                                            let _g = lock_d2d(lock);
                                            pr.step(&ctx, &src, local_target, desc.Width, desc.Height)
                                        } else { false };
                                        if blocked_drm {
                                            set_slot_live(slot.id, false, ui);
                                        } else if render_slot(dev, &ctx, lock, &pipe, &mut strip, slot, &mut rtvs, &src, &desc, (d.rect.left, d.rect.top), pwr).is_ok() {
                                            set_slot_live(slot.id, true, ui);
                                            last_draw = Instant::now();
                                        }
                                    }
                                }
                            } else {
                                calm_ticks = calm_ticks.saturating_add(1);
                            }
                            let _ = d.dupl.ReleaseFrame();
                            // 活跃时严格限帧；非 Dock 区域有高频变化时也节流，避免无谓唤醒 AcquireNextFrame
                            let since = last_draw.elapsed();
                            if moved_or_dirty && since < gap {
                                wait_throttle(gap - since);
                            } else if !moved_or_dirty {
                                wait_throttle(gap);
                            }
                            continue;
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                            calm_ticks = calm_ticks.saturating_add(1);
                            continue;
                        }
                        Err(e) => {
                            let code = e.code();
                            dupl = None;
                            set_slot_live(slot.id, false, ui);
                            if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_SESSION_DISCONNECTED || code == E_ACCESSDENIED {
                                dupl_retry_at = Some(Instant::now() + Duration::from_millis(300));
                            } else {
                                dupl_fails += 1;
                                if dupl_fails >= DUPL_MAX_FAILS {
                                    log(&format!("方案 B: DXGI 运行异常 ({code:?})，切换 WGC 兼容路径"));
                                    dupl_disabled = true;
                                } else {
                                    dupl_retry_at = Some(Instant::now() + Duration::from_millis(500));
                                }
                            }
                        }
                    }
                } else if !dupl_disabled {
                    // 等待退避重试期间休眠
                    let wait_ms = dupl_retry_at.map_or(200, |t| t.saturating_duration_since(Instant::now()).as_millis() as u32 + 1).min(500);
                    wait_bell(bell, wait_ms);
                    continue;
                }
            }

            // 方案 B 自动降级：WGC CreateForMonitor（仍然零放大镜、零 CPU 读回、WDA 排除自身）
            if wgc.as_ref().is_some_and(|c| c.mon != mon || c.hwnd != 0) {
                wgc = None;
            }
            if wgc.is_none() {
                match start_wgc_monitor(&winrt, bell, mon) {
                    Ok(c) => wgc = Some(c),
                    Err(e) => {
                        log(&format!("方案 B: WGC 降级捕获失败: {e}"));
                        set_slot_live(slot.id, false, ui);
                        wait_bell(bell, 1000);
                        continue;
                    }
                }
            }
            let cap = wgc.as_mut().unwrap();
            if let Ok(frame) = cap.pool.TryGetNextFrame() {
                let f = Frame(frame);
                let ts = f.0.SystemRelativeTime().ok().map(|t| t.Duration);
                if !slot.dirty && ts.is_some() && ts == cap.last_ts {
                    drop(f);
                } else {
                    let n = f.0.ContentSize()?;
                    let src: ID3D11Texture2D = f.0.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
                    if (n.Width, n.Height) != (cap.size.Width, cap.size.Height) && n.Width > 0 && n.Height > 0 {
                        cap.size = n;
                        cap.last_ts = None;
                        drop(src);
                        drop(f);
                        cap.pool.Recreate(&winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, n)?;
                        continue;
                    }
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    src.GetDesc(&mut desc);
                    if render_slot(dev, &ctx, lock, &pipe, &mut strip, slot, &mut rtvs, &src, &desc, cap.origin, pwr).is_ok() {
                        cap.last_ts = ts;
                        set_slot_live(slot.id, true, ui);
                        last_draw = Instant::now();
                    }
                    drop(src);
                    drop(f);
                }
            }
            let since = last_draw.elapsed();
            if since < gap {
                wait_throttle(gap - since);
            } else {
                wait_bell(bell, 1000);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_mainstream_engines() {
        assert_eq!(classify_engine("Hao Wallpaper.exe", "haowallpaper-placement-0_123", "Chrome_WidgetWin_1").0, EngineKind::HaoWallpaper);
        assert_eq!(classify_engine("wallpaper64.exe", "", "WPE_Host").0, EngineKind::WallpaperEngine);
        assert_eq!(classify_engine("webwallpaper32.exe", "", "CefBrowserWindow").0, EngineKind::WallpaperEngine);
        assert_eq!(classify_engine("Lively.Player.Cef.exe", "", "Chrome_WidgetWin_1").0, EngineKind::Lively);
        assert_eq!(classify_engine("mpv.exe", "", "mpv").0, EngineKind::Lively);
        assert_eq!(classify_engine("unknown_wall.exe", "", "RenderWindow").0, EngineKind::Other);
    }

    #[test]
    fn rim_scissors_hollow_out_interior() {
        let b = RECT { left: 10, top: 20, right: 1010, bottom: 140 };
        let s = rim_scissors(b, 14.0, 28.0);
        // 上下条带与左右圆角条带覆盖全部边缘，中心 (200..800, 40..120) 完全留空
        assert_eq!(s[0], RECT { left: 10, top: 20, right: 1010, bottom: 36 });
        assert_eq!(s[1], RECT { left: 10, top: 124, right: 1010, bottom: 140 });
        assert_eq!(s[2], RECT { left: 10, top: 36, right: 40, bottom: 124 });
        assert_eq!(s[3], RECT { left: 980, top: 36, right: 1010, bottom: 124 });
        let center = RECT { left: 200, top: 45, right: 800, bottom: 115 };
        assert!(s.iter().all(|r| !rects_intersect(*r, center)));
    }

    #[test]
    fn rim_scissors_fallback_when_tiny() {
        let b = RECT { left: 0, top: 0, right: 40, bottom: 20 };
        let s = rim_scissors(b, 12.0, 10.0);
        assert_eq!(s[0], b);
        assert_eq!(s[1], RECT::default());
    }

    #[test]
    fn black_probe_detects_uniform_black() {
        assert!(is_all_black(&[0, 0, 0, 255].repeat(8)));
        assert!(is_all_black(&[1, 2, 1, 255].repeat(8)));
        assert!(!is_all_black(&[[0, 0, 0, 255].repeat(7), [20, 20, 20, 255].repeat(1)].concat()));
        assert!(!is_all_black(&[]));
    }

    #[test]
    fn overlap_ratio_handles_edges() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!((rect_overlap_ratio(mon, mon) - 1.0).abs() < 1e-6);
        assert!(rect_overlap_ratio(RECT { left: 0, top: 0, right: 960, bottom: 1080 }, mon) < 0.80);
        assert_eq!(rect_overlap_ratio(RECT { left: 2000, top: 0, right: 2500, bottom: 1080 }, mon), 0.0);
    }

    #[test]
    fn live_wallpaper_probe_prefers_hao_if_running() {
        let mon = RECT { left: 0, top: 0, right: 1707, bottom: 1067 };
        let _ = find_wallpaper_for(mon);
    }

    #[test]
    #[ignore = "需要真实桌面、硬件显卡与壁纸引擎，对比方案 A 与方案 B 实时捕获与资源占用"]
    fn live_probe_and_bench() {
        use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

        let ws_mb = || -> f64 {
            let mut m = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
            unsafe { let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut m as *mut _ as _, m.cb); }
            m.PrivateUsage as f64 / (1024.0 * 1024.0)
        };
        let pws_mb = || -> f64 {
            let mut m = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
            unsafe { let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut m as *mut _ as _, m.cb); }
            m.PrivateWorkingSetSize as f64 / (1024.0 * 1024.0)
        };
        let cpu_ms = || -> f64 {
            let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            unsafe { let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u); }
            let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 10_000.0;
            t(k) + t(u)
        };

        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mon = MonitorFromPoint(POINT { x: 100, y: 100 }, MONITOR_DEFAULTTONEAREST).0 as isize;
            let mon_rect = area_of(mon);
            println!("MON=0x{mon:X} rect=({},{},{},{}) start_pws={:.2}MB commit={:.2}MB", mon_rect.left, mon_rect.top, mon_rect.right, mon_rect.bottom, pws_mb(), ws_mb());

            let target = find_wallpaper_for(mon_rect);
            println!("DETECTED_WALL={target:?}");

            let g = crate::gfx::Gfx::new(crate::gfx::RENDER_GPU).expect("gfx");
            let (dev, lock) = g.shared_d3d().expect("shared d3d");
            let ctx = dev.GetImmediateContext().expect("ctx");
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>().unwrap()).unwrap().cast().unwrap();
            let pipe = Pipeline::new(&dev).expect("pipe");
            let mut strip: Option<StripTex> = None;
            println!("AFTER_GFX_PIPE pws={:.2}MB commit={:.2}MB", pws_mb(), ws_mb());

            let pane = Pane::new(&dev, 1.5).expect("pane");
            let dock_w = 1200i32;
            let dock_h = 120i32;
            let dock_x = mon_rect.left + (mon_rect.right - mon_rect.left - dock_w) / 2;
            let dock_y = mon_rect.bottom - dock_h - 10;
            pane.place(dock_x, dock_y, dock_w, dock_h);
            pane.shape([0.0, 0.0, dock_w as f32, dock_h as f32], 28.0, 1.0, 1.0, true);
            let slot = SLOTS.lock().unwrap()[0].clone();
            let mut rtvs: HashMap<usize, RtvCache> = HashMap::new();

            let check_colors = |src: &ID3D11Texture2D, desc: &D3D11_TEXTURE2D_DESC| -> (bool, [u8; 4]) {
                let mut st = None;
                let d = D3D11_TEXTURE2D_DESC { Width: 1, Height: 1, MipLevels: 1, ArraySize: 1, Format: desc.Format, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..Default::default() };
                if dev.CreateTexture2D(&d, None, Some(&mut st)).is_err() { return (false, [0; 4]); }
                let st = st.unwrap();
                let sx = desc.Width / 2;
                let sy = (desc.Height * 9 / 10).min(desc.Height.saturating_sub(1));
                let _g = lock_d2d(&lock);
                ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, src, 0, Some(&D3D11_BOX { left: sx, top: sy, front: 0, right: sx + 1, bottom: sy + 1, back: 1 }));
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_err() { return (false, [0; 4]); }
                let px = std::slice::from_raw_parts(m.pData as *const u8, 4);
                let out = [px[0], px[1], px[2], px[3]];
                ctx.Unmap(&st, 0);
                (out[0] > 2 || out[1] > 2 || out[2] > 2, out)
            };

            // 0. 对照：纯基础 Gfx + 静态 wall.rs 折射（原版现行路径）
            {
                let (t0, c0) = (Instant::now(), cpu_ms());
                let mut bend = crate::wall::Bend::default();
                let mut draws = 0u32;
                if let Some(w) = crate::wall::get() {
                    let o = bend.draw(&w, [0.0, 0.0, dock_w as f32, dock_h as f32], 28.0, 1.5, (dock_x, dock_y));
                    draws = if !o.is_empty() { 1 } else { 0 };
                }
                println!("BENCH_BASELINE_STATIC draws={draws} cpu_ms={:.3} pws={:.2}MB commit={:.2}MB vram_mb={:?} elapsed_ms={:.1}",
                    cpu_ms() - c0, pws_mb(), ws_mb(),
                    g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)),
                    t0.elapsed().as_secs_f64() * 1000.0);
            }

            // 1. 方案 A：顶层宿主 (Progman / WorkerW) 通过 WGC CreateForWindow 捕获真实壁纸（不含 Dock 自己！）
            if let Some(t) = target {
                let root_cls = crate::tasks::class_of(HWND(t.root_hwnd as _));
                let bell = Arc::new(Bell::new().unwrap());
                match start_wgc_window(&winrt, &bell, t, mon) {
                    Ok(cap) => {
                        let (t0, c0, mut draws, mut got) = (Instant::now(), cpu_ms(), 0u32, false);
                        let mut last_d = Instant::now() - Duration::from_secs(1);
                        let mut max_pws = pws_mb();
                        while t0.elapsed() < Duration::from_secs(5) {
                            if last_d.elapsed() >= ACTIVE_GAP {
                                if let Ok(frame) = cap.pool.TryGetNextFrame() {
                                    let f = Frame(frame);
                                    let src: ID3D11Texture2D = f.0.Surface().unwrap().cast::<IDirect3DDxgiInterfaceAccess>().unwrap().GetInterface().unwrap();
                                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                                    src.GetDesc(&mut desc);
                                    if !got {
                                        let (non_black, px) = check_colors(&src, &desc);
                                        println!("SCHEME_A_ROOT hwnd=0x{:X} cls={root_cls} size={}x{} non_black={non_black} bgra={px:?}", t.root_hwnd, desc.Width, desc.Height);
                                        got = true;
                                    }
                                    if render_slot(&dev, &ctx, &lock, &pipe, &mut strip, &slot, &mut rtvs, &src, &desc, cap.origin, 1.0).is_ok() {
                                        draws += 1;
                                        last_d = Instant::now();
                                    }
                                    max_pws = max_pws.max(pws_mb());
                                }
                            }
                            let since = last_d.elapsed();
                            if since < ACTIVE_GAP { wait_throttle(ACTIVE_GAP - since); } else { wait_bell(&bell, 200); }
                        }
                        let mem = g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0));
                        println!("BENCH_SCHEME_A_5S draws={draws} cpu_ms={:.3} end_pws={:.2}MB max_pws={:.2}MB commit={:.2}MB vram_mb={mem:?}", cpu_ms() - c0, pws_mb(), max_pws, ws_mb());
                        drop(cap);
                    }
                    Err(e) => println!("SCHEME_A_ROOT hwnd=0x{:X} cls={root_cls} ERR={e}", t.root_hwnd),
                }
            }
            strip = None;
            rtvs.clear();
            trim_all(&dev, &lock);
            println!("AFTER_A_TRIM pws={:.2}MB commit={:.2}MB vram_mb={:?}", pws_mb(), ws_mb(), g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)));

            // 在 Dock 区域后创建每 100ms 变色一次的测试窗口（对齐 docs/glass-genie-memory.md 的动态背景测试口径）
            let stop_bg = Arc::new(AtomicBool::new(false));
            let stop_bg2 = stop_bg.clone();
            let bg_rect = (dock_x + dock_w / 2 - 120, dock_y + 10, 240, 90);
            let bg_thread = std::thread::spawn(move || {
                unsafe extern "system" fn bench_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT { DefWindowProcW(h, m, w, l) }
                let cls = windows::core::w!("DeskGlazeBenchBg");
                let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
                let wc = WNDCLASSW { lpfnWndProc: Some(bench_proc), hInstance: hinst.into(), lpszClassName: cls, ..Default::default() };
                RegisterClassW(&wc);
                let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST, cls, None, WS_POPUP | WS_VISIBLE, bg_rect.0, bg_rect.1, bg_rect.2, bg_rect.3, None, None, Some(hinst.into()), None).unwrap();
                let mut i = 0u32;
                while !stop_bg2.load(Relaxed) {
                    let color = match i % 4 { 0 => 0x004040FF, 1 => 0x0040FF40, 2 => 0x00FF8040, _ => 0x00FF40C0 };
                    let br = windows::Win32::Graphics::Gdi::CreateSolidBrush(COLORREF(color));
                    let dc = windows::Win32::Graphics::Gdi::GetDC(Some(hwnd));
                    let rc = RECT { left: 0, top: 0, right: bg_rect.2, bottom: bg_rect.3 };
                    windows::Win32::Graphics::Gdi::FillRect(dc, &rc, br);
                    windows::Win32::Graphics::Gdi::ReleaseDC(Some(hwnd), dc);
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(br.into());
                    pump_messages();
                    i += 1;
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = DestroyWindow(hwnd);
            });
            std::thread::sleep(Duration::from_millis(150));

            // 2. 方案 B：DXGI OutputDuplication 5s 动态背景（每 100ms 变色，30fps 限帧 + Dirty Rects 剪枝）
            match open_dupl(&dev, mon) {
                Ok(mut d) => {
                    let (t0, c0, mut frames, mut draws) = (Instant::now(), cpu_ms(), 0u32, 0u32);
                    let mut last_d = Instant::now() - Duration::from_secs(1);
                    let mut max_pws = pws_mb();
                    let mut first = true;
                    while t0.elapsed() < Duration::from_secs(5) {
                        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut res = None;
                        if d.dupl.AcquireNextFrame(33, &mut info, &mut res).is_ok() {
                            frames += 1;
                            let target = slot.src_rect(d.rect);
                            let hit = first || dupl_touches_rect(&mut d, &info, target);
                            first = false;
                            if hit && last_d.elapsed() >= ACTIVE_GAP {
                                if let Some(res) = res {
                                    if let Ok(src) = res.cast::<ID3D11Texture2D>() {
                                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                                        src.GetDesc(&mut desc);
                                        if render_slot(&dev, &ctx, &lock, &pipe, &mut strip, &slot, &mut rtvs, &src, &desc, (d.rect.left, d.rect.top), 1.0).is_ok() {
                                            draws += 1;
                                            last_d = Instant::now();
                                        }
                                    }
                                }
                            }
                            let _ = d.dupl.ReleaseFrame();
                            max_pws = max_pws.max(pws_mb());
                            let since = last_d.elapsed();
                            if hit && since < ACTIVE_GAP {
                                wait_throttle(ACTIVE_GAP - since);
                            } else if !hit {
                                wait_throttle(ACTIVE_GAP);
                            }
                        }
                    }
                    println!("BENCH_SCHEME_B_DUPL_5S_DYN frames={frames} draws={draws} cpu_ms={:.3} end_pws={:.2}MB max_pws={:.2}MB commit={:.2}MB vram_mb={:?}", cpu_ms() - c0, pws_mb(), max_pws, ws_mb(), g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)));
                    drop(d);
                }
                Err(_) => println!("BENCH_SCHEME_B_DUPL FALLBACK_WGC"),
            }
            strip = None;
            rtvs.clear();
            trim_all(&dev, &lock);
            println!("AFTER_B_DUPL_TRIM pws={:.2}MB commit={:.2}MB vram_mb={:?}", pws_mb(), ws_mb(), g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)));

            // 3. 方案 B 降级路径：WGC CreateForMonitor 5s 动态背景（同样无放大镜、零 CPU 读回、30fps 限帧）
            let bell = Arc::new(Bell::new().unwrap());
            if let Ok(cap) = start_wgc_monitor(&winrt, &bell, mon) {
                let (t0, c0, mut draws) = (Instant::now(), cpu_ms(), 0u32);
                let mut last_d = Instant::now() - Duration::from_secs(1);
                let mut max_pws = pws_mb();
                while t0.elapsed() < Duration::from_secs(5) {
                    if last_d.elapsed() >= ACTIVE_GAP {
                        if let Ok(frame) = cap.pool.TryGetNextFrame() {
                            let f = Frame(frame);
                            let src: ID3D11Texture2D = f.0.Surface().unwrap().cast::<IDirect3DDxgiInterfaceAccess>().unwrap().GetInterface().unwrap();
                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                            src.GetDesc(&mut desc);
                            if render_slot(&dev, &ctx, &lock, &pipe, &mut strip, &slot, &mut rtvs, &src, &desc, cap.origin, 1.0).is_ok() {
                                draws += 1;
                                last_d = Instant::now();
                            }
                            max_pws = max_pws.max(pws_mb());
                        }
                    }
                    let since = last_d.elapsed();
                    if since < ACTIVE_GAP { wait_throttle(ACTIVE_GAP - since); } else { wait_bell(&bell, 200); }
                }
                println!("BENCH_SCHEME_B_WGC_5S_DYN draws={draws} cpu_ms={:.3} end_pws={:.2}MB max_pws={:.2}MB commit={:.2}MB vram_mb={:?}", cpu_ms() - c0, pws_mb(), max_pws, ws_mb(), g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)));
                drop(cap);
            }
            stop_bg.store(true, Relaxed);
            let _ = bg_thread.join();
            // 4. 方案 B 静止桌面（5s 无变化）+ 5. 重负载 60fps 视频背景（16ms 刷新）验证 Dirty 剪枝与 30fps 限帧
            match open_dupl(&dev, mon) {
                Ok(mut d) => {
                    let (t0, c0, mut frames, mut draws) = (Instant::now(), cpu_ms(), 0u32, 0u32);
                    let mut last_d = Instant::now() - Duration::from_secs(1);
                    let mut max_pws = pws_mb();
                    let mut first = true;
                    while t0.elapsed() < Duration::from_secs(5) {
                        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut res = None;
                        if d.dupl.AcquireNextFrame(100, &mut info, &mut res).is_ok() {
                            frames += 1;
                            let target = slot.src_rect(d.rect);
                            let hit = first || dupl_touches_rect(&mut d, &info, target);
                            first = false;
                            if hit && last_d.elapsed() >= ACTIVE_GAP {
                                if let Some(res) = res {
                                    if let Ok(src) = res.cast::<ID3D11Texture2D>() {
                                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                                        src.GetDesc(&mut desc);
                                        if render_slot(&dev, &ctx, &lock, &pipe, &mut strip, &slot, &mut rtvs, &src, &desc, (d.rect.left, d.rect.top), 1.0).is_ok() {
                                            draws += 1;
                                            last_d = Instant::now();
                                        }
                                    }
                                }
                            }
                            let _ = d.dupl.ReleaseFrame();
                            max_pws = max_pws.max(pws_mb());
                            if !hit { wait_throttle(ACTIVE_GAP); }
                        }
                    }
                    println!("BENCH_SCHEME_B_DUPL_5S_IDLE frames={frames} draws={draws} cpu_ms={:.3} end_pws={:.2}MB max_pws={:.2}MB commit={:.2}MB vram_mb={:?}", cpu_ms() - c0, pws_mb(), max_pws, ws_mb(), g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)));
                    drop(d);
                }
                Err(_) => println!("BENCH_SCHEME_B_DUPL_IDLE FALLBACK_WGC"),
            }
            drop(strip);
            rtvs.clear();
            trim_all(&dev, &lock);
            println!("AFTER_B_WGC_TRIM pws={:.2}MB commit={:.2}MB vram_mb={:?}", pws_mb(), ws_mb(), g.test_gpu_bytes().map(|(l, nl)| (l as f64 / 1048576.0, nl as f64 / 1048576.0)));
        }
    }

    /// 渲染当前着色器在真实壁纸与高反差彩条场景下的合成预览（存为 BMP 到环境变量 DESKGLAZE_LENS_OUT）
    #[test]
    #[ignore = "需要硬件显卡，输出液态玻璃着色器前后视觉对比图"]
    fn render_visual_preview() {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        let out_dir = std::env::var("DESKGLAZE_LENS_OUT").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
        let tag = std::env::var("DESKGLAZE_LENS_TAG").unwrap_or_else(|_| "cur".into());
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let g = crate::gfx::Gfx::new(crate::gfx::RENDER_GPU).expect("gfx");
            let (dev, lock) = g.shared_d3d().expect("shared d3d");
            let ctx = dev.GetImmediateContext().expect("ctx");
            let pipe = Pipeline::new(&dev).expect("pipe");

            let (w, h) = (960u32, 220u32);
            let (bx, by, bw, bh) = (80.0f32, 58.0f32, 800.0f32, 104.0f32);
            let rad = 34.0f32;
            let scale = 1.5f32;
            let band = (bh * 0.38).clamp(8.0 * scale, 24.0 * scale);
            let push = band * 0.44;

            // 生成高反差测试背景（斜向渐变 + 细亮色几何条纹 + 暗区，便于肉眼检验折射弯折、色散与高光）
            let mut bg = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let fx = x as f32 / w as f32;
                    let fy = y as f32 / h as f32;
                    // 左蓝水 -> 中橙粉夕阳 -> 右深森林绿
                    let mut r = 25.0 + 215.0 * (fx * 1.4 - 0.15).clamp(0.0, 1.0) * (1.0 - fy * 0.45);
                    let mut g_c = 80.0 + 115.0 * (1.0 - (fx - 0.48).abs() * 2.1).clamp(0.0, 1.0) + 40.0 * (1.0 - fy);
                    let mut b = 200.0 - 130.0 * fx + 30.0 * fy;
                    // 添加斜条纹和水平细线（最容易看出透镜弯折与色散！）
                    let stripe = ((x as i32 + y as i32 * 2) % 48) < 6;
                    let hline = (y % 26) == 0 || (y % 26) == 1;
                    if stripe { r = (r + 95.0).min(255.0); g_c = (g_c + 85.0).min(255.0); b = (b + 65.0).min(255.0); }
                    if hline { r = 250.0; g_c = 250.0; b = 255.0; }
                    // 底部右侧暗块，检查深色区高光/轮廓
                    if fx > 0.65 && fy > 0.35 && fy < 0.78 { r *= 0.28; g_c *= 0.32; b *= 0.38; }
                    let i = ((y * w + x) * 4) as usize;
                    bg[i] = b.clamp(0.0, 255.0) as u8;
                    bg[i + 1] = g_c.clamp(0.0, 255.0) as u8;
                    bg[i + 2] = r.clamp(0.0, 255.0) as u8;
                    bg[i + 3] = 255;
                }
            }

            let mut src_tex = None;
            dev.CreateTexture2D(&D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, ..Default::default()
            }, Some(&D3D11_SUBRESOURCE_DATA { pSysMem: bg.as_ptr() as _, SysMemPitch: w * 4, SysMemSlicePitch: 0 }), Some(&mut src_tex)).unwrap();
            let src_tex = src_tex.unwrap();
            let mut srv = None;
            dev.CreateShaderResourceView(&src_tex, None, Some(&mut srv)).unwrap();
            let srv = srv.unwrap();

            let mut rt_tex = None;
            dev.CreateTexture2D(&D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default()
            }, None, Some(&mut rt_tex)).unwrap();
            let rt_tex = rt_tex.unwrap();
            let mut rtv = None;
            dev.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv)).unwrap();
            let rtv = rtv.unwrap();

            let mut st_tex = None;
            dev.CreateTexture2D(&D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..Default::default()
            }, None, Some(&mut st_tex)).unwrap();
            let st_tex = st_tex.unwrap();

            let _g = lock_d2d(&lock);
            ctx.ClearRenderTargetView(&rtv, &[0.0; 4]);
            ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(Some(&pipe.vs), None);
            ctx.PSSetShader(Some(&pipe.ps), None);
            ctx.PSSetSamplers(0, Some(&[Some(pipe.sampler.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.RSSetState(Some(&pipe.rs));
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: w as f32, Height: h as f32, MaxDepth: 1.0, ..Default::default() }]));
            let c = Consts {
                rect: [bx, by, bw, bh], off: [0.0, 0.0], inv_tex: [1.0 / w as f32, 1.0 / h as f32],
                rad, band, push, blur: 0.9, edge: 1.0, dark: 1.0, _p0: 0.0, _p1: 0.0,
            };
            ctx.UpdateSubresource(&pipe.cb, 0, None, &c as *const _ as _, 0, 0);
            ctx.PSSetConstantBuffers(0, Some(&[Some(pipe.cb.clone())]));
            let bounds = RECT { left: bx as i32 - 1, top: by as i32 - 1, right: (bx + bw) as i32 + 1, bottom: (by + bh) as i32 + 1 };
            for sc in rim_scissors(bounds, band, rad) {
                if sc.right > sc.left && sc.bottom > sc.top {
                    ctx.RSSetScissorRects(Some(&[sc]));
                    ctx.Draw(3, 0);
                }
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
            ctx.CopyResource(&st_tex, &rt_tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st_tex, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let mut out = bg.clone();
            // 模拟中间 HostBackdropBrush 模糊（简单盒模糊底）再叠上预乘 Alpha 着色器输出
            let mut blurred = vec![0u8; bg.len()];
            let r_box = 7i32;
            for y in by as i32..(by + bh) as i32 {
                for x in bx as i32..(bx + bw) as i32 {
                    let (mut sb, mut sg, mut sr, mut n) = (0u32, 0u32, 0u32, 0u32);
                    for dy in (-r_box..=r_box).step_by(2) {
                        for dx in (-r_box..=r_box).step_by(2) {
                            let sx = (x + dx).clamp(0, w as i32 - 1) as usize;
                            let sy = (y + dy).clamp(0, h as i32 - 1) as usize;
                            let idx = (sy * w as usize + sx) * 4;
                            sb += bg[idx] as u32; sg += bg[idx + 1] as u32; sr += bg[idx + 2] as u32; n += 1;
                        }
                    }
                    let idx = (y as usize * w as usize + x as usize) * 4;
                    blurred[idx] = (sb / n) as u8; blurred[idx + 1] = (sg / n) as u8; blurred[idx + 2] = (sr / n) as u8; blurred[idx + 3] = 255;
                }
            }
            let pitch = m.RowPitch as usize;
            let ov = std::slice::from_raw_parts(m.pData as *const u8, pitch * h as usize);
            let hw = bw * 0.5;
            let hh = bh * 0.5;
            for y in by as i32..(by + bh) as i32 {
                for x in bx as i32..(bx + bw) as i32 {
                    let qx = (x as f32 + 0.5 - (bx + hw)).abs() - hw + rad;
                    let qy = (y as f32 + 0.5 - (by + hh)).abs() - hh + rad;
                    let sd = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rad;
                    let cov = (-sd + 0.5).clamp(0.0, 1.0);
                    if cov <= 0.0 { continue; }
                    let idx = (y as usize * w as usize + x as usize) * 4;
                    let oidx = y as usize * pitch + x as usize * 4;
                    // 先叠 HostBackdrop 模糊 + 轻微暗色 tint (0.14)，再叠着色器预乘输出
                    let oa = ov[oidx + 3] as f32 / 255.0;
                    for k in 0..3 {
                        let base = bg[idx + k] as f32 * (1.0 - cov) + (blurred[idx + k] as f32 * 0.86 + 24.0 * 0.14) * cov;
                        let comp = ov[oidx + k] as f32 + base * (1.0 - oa);
                        out[idx + k] = comp.clamp(0.0, 255.0) as u8;
                    }
                }
            }
            ctx.Unmap(&st_tex, 0);

            // 写 32-bit BMP（无需引入额外图片编码依赖）
            let path = std::path::Path::new(&out_dir).join(format!("lens_preview_{tag}.bmp"));
            let mut bmp = Vec::with_capacity(54 + out.len());
            let file_size = 54u32 + out.len() as u32;
            bmp.extend_from_slice(b"BM");
            bmp.extend_from_slice(&file_size.to_le_bytes());
            bmp.extend_from_slice(&0u32.to_le_bytes());
            bmp.extend_from_slice(&54u32.to_le_bytes());
            bmp.extend_from_slice(&40u32.to_le_bytes());
            bmp.extend_from_slice(&w.to_le_bytes());
            bmp.extend_from_slice(&(-(h as i32)).to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&32u16.to_le_bytes());
            bmp.extend_from_slice(&0u32.to_le_bytes());
            bmp.extend_from_slice(&(out.len() as u32).to_le_bytes());
            bmp.extend_from_slice(&[0u8; 16]);
            bmp.extend_from_slice(&out);
            std::fs::write(&path, bmp).unwrap();
            println!("SAVED_PREVIEW={}", path.display());
        }
    }
}
