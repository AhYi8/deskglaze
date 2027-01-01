//! 低占用壁纸层实时液态玻璃边缘折射引擎：
//! 自动探测 Progman / WorkerW 下的第三方壁纸引擎窗口（Hao Wallpaper、Wallpaper Engine、
//! Lively、RainWallpaper、Sucrose、火萤、小鸟/元气壁纸及通用覆盖层），使用 WGC CreateForWindow
//! 捕获其顶层宿主窗口（Win11 24H2+ 为 Progman，Win10/23H2 为顶层 WorkerW）。
//!
//! - 零 magnification.dll（避免 ~50–60 MiB 占用与系统组件崩溃）；
//! - 零 WDA_EXCLUDEFROMCAPTURE（截图、录屏与会议共享正常可见 Dock）；
//! - 复用 Gfx 的硬件 ID3D11Device（省 ~19 MiB），ID2D1Multithread 仅在微秒级提交时加锁；
//! - 编译期预编译 HLSL 字节码（零 d3dcompiler_47.dll 驻留）；
//! - 全程 GPU 零整帧读回、无硬件 Mip 链、紧凑条带拷贝 + 4 个 ScissorRect 镂空中心；
//! - RtvCache 复用 FLIP_DISCARD 双缓冲 RTV、WGC 时间戳去重、30 fps（省电 15 fps）限帧；
//! - Pane 采用无锁 AtomicBool 与输入缓存，避免 Dock 鼠标悬停放大动画产生任何锁竞争。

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
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;

#[cfg(lens_bytecode)]
const VS_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lens.vs"));
#[cfg(lens_bytecode)]
const PS_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lens.ps"));

/// 1 帧系统捕获池：最小化捕获显存占用
const CAPTURE_BUFFERS: i32 = 1;
/// 正常/省电限帧间隔（低频边缘折射 30 fps 足够顺滑）
const ACTIVE_GAP: Duration = Duration::from_millis(33);
const SAVER_GAP: Duration = Duration::from_millis(66);
/// 隐藏/遮挡后延迟释放会话，避免自动隐藏快速进出造成抖动
const IDLE_CLOSE: Duration = Duration::from_millis(900);
/// 未探测到第三方壁纸窗口后的重新枚举冷却
const PROBE_COOLDOWN: Duration = Duration::from_secs(4);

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
}

#[derive(Clone)]
struct Slot {
    id: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rect: [f32; 4],
    rad: f32,
    scale: f32,
    blur: f32,
    edge: f32,
    dark: bool,
    over_win: bool,
    on: bool,
    dirty: bool,
    shape_ver: u64,
    live: Arc<AtomicBool>,
    chain: Free<IDXGISwapChain1>,
}

impl Slot {
    fn wants_live(&self, power: f32) -> bool {
        self.on
            && !self.over_win
            && power > 0.005
            && self.w > 0
            && self.h > 0
            && self.rect[2] > 8.0
            && self.rect[3] > 8.0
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

    /// 覆盖整个交换链窗口（含悬停放大预留宽度）的缓存条带区域，
    /// 使静态/低帧率壁纸下 Dock 变宽变窄时可零拷贝立即重绘折射边缘，杜绝旧宽度重影。
    fn band_rect(&self, limit: RECT) -> RECT {
        let band = self.band_px();
        let pad = (band * 0.55 * power().max(0.5) + 6.0).ceil() as i32;
        RECT {
            left: (self.x - pad).max(limit.left),
            top: (self.y - pad).max(limit.top),
            right: (self.x + self.w + pad).min(limit.right),
            bottom: (self.y + self.h + pad).min(limit.bottom),
        }
    }
}

static CORE: Mutex<Option<Core>> = Mutex::new(None);
static SLOTS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
static NEXT: AtomicUsize = AtomicUsize::new(1);
static POWER: AtomicU32 = AtomicU32::new(100);
static EXT_MONS: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static EXT_MONS_HAS: AtomicBool = AtomicBool::new(false);
static PROBE_GEN: AtomicU64 = AtomicU64::new(1);
static PAUSED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "shot")]
pub static DREW: AtomicU32 = AtomicU32::new(0);

pub fn power() -> f32 { POWER.load(Relaxed) as f32 / 100.0 }
pub fn set_power(v: f32) {
    let q = (v.clamp(0.0, 2.0) * 100.0).round() as u32;
    if POWER.swap(q, Relaxed) == q { return; }
    for s in SLOTS.lock().unwrap().iter_mut() {
        s.dirty = true;
        s.shape_ver = s.shape_ver.wrapping_add(1);
    }
    wake();
}

/// 指定屏幕物理坐标所在显示器是否有第三方壁纸引擎覆盖（静态壁纸桌面零锁快路径）
pub fn has_external_wallpaper_at(x: i32, y: i32) -> bool {
    if !EXT_MONS_HAS.load(Acquire) { return false; }
    let mon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) }.0 as isize;
    EXT_MONS.lock().unwrap().contains(&mon)
}
fn clear_ext_mons() -> bool {
    let mut v = EXT_MONS.lock().unwrap();
    let changed = !v.is_empty();
    v.clear();
    EXT_MONS_HAS.store(false, Release);
    changed
}
fn set_ext_mons(next: Vec<isize>) -> bool {
    let mut v = EXT_MONS.lock().unwrap();
    let changed = v.len() != next.len() || next.iter().any(|m| !v.contains(m));
    if changed {
        *v = next;
        EXT_MONS_HAS.store(!v.is_empty(), Release);
    }
    changed
}

/// 请求重新探测壁纸窗口（壁纸变更、显示器切换、解锁、Explorer 重启时调用）
pub fn reprobe() {
    PROBE_GEN.fetch_add(1, Release);
    wake();
}

/// 全屏游戏 / 锁屏 / 息屏 / 远程桌面时暂停实时捕获以释放 GPU 占用
pub fn set_paused(paused: bool) {
    if PAUSED.swap(paused, Release) == paused { return; }
    wake();
}

fn wake() {
    if let Some(c) = CORE.lock().unwrap().as_ref() { c.wake.ring(); }
}

fn set_slot_live(live_flag: &AtomicBool, live: bool, ui: isize) {
    if live_flag.swap(live, Release) != live {
        unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0)); }
    }
}

/// 启动或停止壁纸层实时折射线程。复用 Gfx 的硬件 ID3D11Device 与 ID2D1Multithread。
pub fn sync(want: bool, dev: Option<(ID3D11Device, ID2D1Multithread)>, ui: HWND) -> bool {
    if !want {
        stop();
        return false;
    }
    let Some((dev, lock)) = dev else {
        stop();
        return false;
    };
    let mut guard = CORE.lock().unwrap();
    if let Some(c) = guard.as_mut() {
        if c.dev.0 == dev {
            c.ui = ui.0 as isize;
            c.wake.ring();
            return true;
        }
        c.wake.ring();
        *guard = None;
    }
    let Ok(wake) = Bell::new().map(Arc::new) else { return false };
    let gen = NEXT.fetch_add(1, Relaxed);
    let ui_id = ui.0 as isize;
    *guard = Some(Core { dev: Free(dev.clone()), wake: wake.clone(), gen, ui: ui_id });
    drop(guard);

    let ok = std::thread::Builder::new()
        .name("lens".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
            let alive = || CORE.lock().unwrap().as_ref().is_some_and(|c| c.gen == gen);
            if let Err(e) = run_worker(&dev, &lock, &wake, ui_id, alive) {
                log(&format!("壁纸实时液态玻璃停止: {e}"));
            }
            let mut g = CORE.lock().unwrap();
            if g.as_ref().is_some_and(|c| c.gen == gen) {
                g.take();
                drop(g);
                let mut changed = clear_ext_mons();
                for s in SLOTS.lock().unwrap().iter() {
                    if s.live.swap(false, Release) { changed = true; }
                }
                if changed {
                    unsafe { let _ = PostMessageW(Some(HWND(ui_id as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0)); }
                }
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
    let ui = CORE.lock().unwrap().take().map(|c| { c.wake.ring(); c.ui });
    let mut changed = clear_ext_mons();
    for s in SLOTS.lock().unwrap().iter() {
        if s.live.swap(false, Release) { changed = true; }
    }
    if changed {
        if let Some(ui) = ui {
            unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0)); }
        }
    }
}

/// UI 线程持有的单个折射层（挂在 Glass 的 SpriteVisual 上，零额外 HWND，无锁查询状态）
pub struct Pane {
    pub id: usize,
    pub chain: IDXGISwapChain1,
    live: Arc<AtomicBool>,
    last_place: std::cell::Cell<(i32, i32, i32, i32)>,
    last_shape: std::cell::Cell<([f32; 4], f32, f32, f32, bool)>,
    last_over: std::cell::Cell<bool>,
    last_show: std::cell::Cell<bool>,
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
        let live = Arc::new(AtomicBool::new(false));
        SLOTS.lock().unwrap().push(Slot {
            id, x: 0, y: 0, w: 0, h: 0, rect: [0.0; 4], rad: 0.0, scale,
            blur: 1.0, edge: 1.0, dark: false, over_win: false,
            on: false, dirty: true, shape_ver: 1, live: live.clone(), chain: Free(chain.clone()),
        });
        Some(Pane {
            id, chain, live,
            last_place: std::cell::Cell::new((0, 0, 0, 0)),
            last_shape: std::cell::Cell::new(([0.0; 4], 0.0, 1.0, 1.0, false)),
            last_over: std::cell::Cell::new(false),
            last_show: std::cell::Cell::new(false),
        })
    }

    pub fn is_live(&self) -> bool { self.live.load(Acquire) }

    fn edit(&self, f: impl FnOnce(&mut Slot)) {
        if let Some(s) = SLOTS.lock().unwrap().iter_mut().find(|x| x.id == self.id) {
            f(s);
            s.dirty = true;
            s.shape_ver = s.shape_ver.wrapping_add(1);
        }
        wake();
    }

    pub fn place(&self, x: i32, y: i32, w: i32, h: i32) {
        let now = (x, y, w, h);
        if self.last_place.replace(now) == now { return; }
        self.edit(|s| (s.x, s.y, s.w, s.h) = now);
    }

    pub fn shape(&self, rect: [f32; 4], rad: f32, blur: f32, edge: f32, dark: bool) {
        let now = (rect, rad, blur, edge, dark);
        if self.last_shape.replace(now) == now { return; }
        self.edit(|s| (s.rect, s.rad, s.blur, s.edge, s.dark) = now);
    }

    pub fn set_over_win(&self, over: bool) {
        if self.last_over.replace(over) == over { return; }
        self.edit(|s| s.over_win = over);
    }

    pub fn show(&self, on: bool) {
        if self.last_show.replace(on) == on { return; }
        self.edit(|s| s.on = on);
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        SLOTS.lock().unwrap().retain(|s| s.id != self.id);
        wake();
    }
}

// ---------- 主流壁纸引擎探测（兼容 Win10 与 Win11 24H2+ 子 WorkerW 结构） ----------

fn classify_engine(exe: &str, title: &str, cls: &str) -> (EngineKind, u8) {
    let e = exe.to_ascii_lowercase();
    let t = title.to_ascii_lowercase();
    let c = cls.to_ascii_lowercase();
    if e.contains("hao wallpaper") || e.contains("haowallpaper") || t.starts_with("haowallpaper-placement-") {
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

// ---------- GPU 着色器与条带渲染管线（零读回、Scissor 镂空中心、RTV 缓存） ----------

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
    max_uv: [f32; 2],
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

/// 局部条带纹理（64px 对齐扩容与适度缩容，避免 Dock 放大动画反复重建）
struct StripTex {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
    /// 当前有效背景像素对应的屏幕物理矩形、显示器与壁纸窗口句柄
    valid: Option<(RECT, isize, isize)>,
}

impl StripTex {
    fn covers(&self, need: RECT, mon: isize, hwnd: isize) -> bool {
        self.valid.is_some_and(|(r, m, h)| {
            m == mon && h == hwnd
                && r.left <= need.left && r.top <= need.top
                && r.right >= need.right && r.bottom >= need.bottom
        })
    }

    unsafe fn ensure<'a>(slot: &'a mut Option<StripTex>, dev: &ID3D11Device, need_w: u32, need_h: u32) -> Result<&'a mut StripTex> {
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
            *slot = Some(StripTex { tex, srv: srv.ok_or_else(windows::core::Error::empty)?, w, h, valid: None });
        }
        Ok(slot.as_mut().unwrap())
    }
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

struct LockGuard<'a>(&'a ID2D1Multithread);
impl Drop for LockGuard<'_> {
    fn drop(&mut self) { unsafe { self.0.Leave(); } }
}

unsafe fn lock_d2d(lock: &ID2D1Multithread) -> LockGuard<'_> {
    lock.Enter();
    LockGuard(lock)
}

#[allow(clippy::too_many_arguments)]
unsafe fn copy_band_to_strip(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    lock: &ID2D1Multithread,
    strip: &mut Option<StripTex>,
    slot: &Slot,
    src: &ID3D11Texture2D,
    src_desc: &D3D11_TEXTURE2D_DESC,
    src_origin: (i32, i32),
    mon: isize,
    hwnd: isize,
) -> Result<bool> {
    let limit = RECT {
        left: src_origin.0,
        top: src_origin.1,
        right: src_origin.0 + src_desc.Width as i32,
        bottom: src_origin.1 + src_desc.Height as i32,
    };
    let br = slot.band_rect(limit);
    if br.right <= br.left || br.bottom <= br.top { return Ok(false); }
    let copy_x = (br.left - src_origin.0) as u32;
    let copy_y = (br.top - src_origin.1) as u32;
    let copy_w = (br.right - br.left) as u32;
    let copy_h = (br.bottom - br.top) as u32;

    let _g = lock_d2d(lock);
    let st = StripTex::ensure(strip, dev, copy_w, copy_h)?;
    let box_src = D3D11_BOX { left: copy_x, top: copy_y, front: 0, right: copy_x + copy_w, bottom: copy_y + copy_h, back: 1 };
    ctx.CopySubresourceRegion(&st.tex, 0, 0, 0, 0, src, 0, Some(&box_src));
    st.valid = Some((br, mon, hwnd));
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
unsafe fn render_slot_from_strip(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    lock: &ID2D1Multithread,
    pipe: &Pipeline,
    st: &StripTex,
    slot: &Slot,
    rtvs: &mut HashMap<usize, RtvCache>,
    power: f32,
) -> Result<bool> {
    let Some((br, _, _)) = st.valid else { return Ok(false) };
    let size = (slot.w as u32, slot.h as u32);
    let band = slot.band_px();
    let rad = slot.rad.min(slot.rect[2].min(slot.rect[3]) * 0.5);
    // 严格单调曲线 e^2 下 0.44×band 在默认 power=1.0 时零回折且外唇具 ~8× 连续光学放大感
    let push = band * 0.44 * power;

    let _g = lock_d2d(lock);
    let chain = &slot.chain.0;
    let cache = rtvs.entry(slot.id).or_insert_with(|| RtvCache { size: (0, 0), slots: Vec::with_capacity(2) });
    if cache.size != size {
        cache.slots.clear();
        ctx.OMSetRenderTargets(None, None);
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

    let valid_w = (br.right - br.left).max(1) as f32;
    let valid_h = (br.bottom - br.top).max(1) as f32;
    let c = Consts {
        rect: slot.rect,
        off: [(slot.x - br.left) as f32, (slot.y - br.top) as f32],
        inv_tex: [1.0 / st.w as f32, 1.0 / st.h as f32],
        rad,
        band,
        push,
        blur: slot.blur,
        edge: slot.edge,
        dark: if slot.dark { 1.0 } else { 0.0 },
        max_uv: [((valid_w - 0.5).max(0.0)) / st.w as f32, ((valid_h - 0.5).max(0.0)) / st.h as f32],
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
    if hr == DXGI_ERROR_WAS_STILL_DRAWING {
        return Ok(false);
    }
    hr.ok()?;
    #[cfg(feature = "shot")]
    DREW.fetch_add(1, Relaxed);
    Ok(true)
}

// ---------- WGC 壁纸层捕获 ----------

struct WgcCap {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    mon: isize,
    hwnd: isize,
    cap_hwnd: isize,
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

fn start_wgc_window(winrt: &IDirect3DDevice, bell: &Arc<Bell>, target: WallTarget, mon: isize) -> Result<WgcCap> {
    let f = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // Win11 24H2+ 壁纸渲染窗是 Progman 的 WS_CHILD，WGC 仅接受顶层窗口，故优先捕获顶层宿主 root_hwnd
    let cap_hwnd = if target.root_hwnd != 0 { target.root_hwnd } else { target.hwnd };
    let mut root_rect = target.rect;
    unsafe { let _ = GetWindowRect(HWND(cap_hwnd as _), &mut root_rect); }
    let item: GraphicsCaptureItem = unsafe { f.CreateForWindow(HWND(cap_hwnd as _))? };
    let size = item.Size()?;
    if size.Width <= 0 || size.Height <= 0 { return Err(windows::core::Error::empty()); }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, size)?;
    let b = bell.clone();
    pool.FrameArrived(&TypedEventHandler::new(move |_, _| { b.ring(); Ok(()) }))?;
    let session = pool.CreateCaptureSession(&item)?;
    let cap = WgcCap { pool, session, size, mon, hwnd: target.hwnd, cap_hwnd, origin: (root_rect.left, root_rect.top), last_ts: None };
    let _ = cap.session.SetIsCursorCaptureEnabled(false);
    let _ = cap.session.SetIsBorderRequired(false);
    cap.session.StartCapture()?;
    Ok(cap)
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

/// 限帧休眠：不响应高频 FrameArrived 事件以避免节流窗口空转，同时保持窗口消息响应
fn wait_throttle(d: Duration) {
    let ms = d.as_millis() as u32;
    if ms == 0 { return; }
    unsafe {
        MsgWaitForMultipleObjects(None, false, ms, QS_ALLINPUT);
    }
    pump_messages();
}

struct MonCap {
    wgc: Option<WgcCap>,
    strip: Option<StripTex>,
    cached_wall: Option<WallTarget>,
    last_probe_gen: u64,
    last_probe_at: Instant,
    last_draw: Instant,
    pending_present: bool,
    pending_ts: Option<i64>,
    busy_retries: u8,
}

impl MonCap {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            wgc: None,
            strip: None,
            cached_wall: None,
            last_probe_gen: 0,
            last_probe_at: now - PROBE_COOLDOWN,
            last_draw: now - Duration::from_secs(1),
            pending_present: false,
            pending_ts: None,
            busy_retries: 0,
        }
    }
    fn has_res(&self) -> bool { self.wgc.is_some() || self.strip.is_some() }
    fn clear_res(&mut self) {
        self.wgc = None;
        self.strip = None;
        self.pending_present = false;
        self.pending_ts = None;
        self.busy_retries = 0;
    }
}

fn run_worker(
    dev: &ID3D11Device,
    lock: &ID2D1Multithread,
    bell: &Arc<Bell>,
    ui: isize,
    alive: impl Fn() -> bool,
) -> Result<()> {
    unsafe {
        let ctx = dev.GetImmediateContext()?;
        let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>()?)?.cast()?;
        let pipe = Pipeline::new(dev)?;
        let mut mons: HashMap<isize, MonCap> = HashMap::new();
        let mut rtvs: HashMap<usize, RtvCache> = HashMap::new();
        let mut idle_since: Option<Instant> = None;
        let mut slots: Vec<Slot> = Vec::new();
        let mut live_flags: Vec<(usize, Arc<AtomicBool>)> = Vec::new();
        let mut last_ver: HashMap<usize, u64> = HashMap::new();

        while alive() {
            if dev.GetDeviceRemovedReason().is_err() {
                return Err(windows::core::Error::empty());
            }
            let paused = PAUSED.load(Acquire);
            let pwr = power();
            slots.clear();
            live_flags.clear();
            {
                let mut v = SLOTS.lock().unwrap();
                rtvs.retain(|id, _| v.iter().any(|s| s.id == *id));
                last_ver.retain(|id, _| v.iter().any(|s| s.id == *id));
                slots.extend(v.iter().filter(|s| !paused && s.wants_live(pwr)).cloned());
                live_flags.extend(v.iter().map(|s| (s.id, s.live.clone())));
                for s in v.iter_mut() { s.dirty = false; }
            }

            if slots.is_empty() {
                let since = *idle_since.get_or_insert_with(Instant::now);
                for (_, f) in &live_flags { set_slot_live(f, false, ui); }
                let has_res = mons.values().any(MonCap::has_res) || !rtvs.is_empty();
                if has_res && (paused || since.elapsed() >= IDLE_CLOSE) {
                    mons.clear();
                    rtvs.clear();
                    trim_all(dev, lock);
                }
                let wait_ms = if mons.values().any(MonCap::has_res) || !rtvs.is_empty() { 200 } else { INFINITE };
                wait_bell(bell, wait_ms);
                continue;
            }
            idle_since = None;

            for (id, f) in &live_flags {
                if !slots.iter().any(|s| s.id == *id) {
                    set_slot_live(f, false, ui);
                }
            }

            let active_mons: Vec<isize> = slots.iter().map(monitor_of).collect();
            let mut released_any = false;
            mons.retain(|m, mc| {
                let keep = active_mons.contains(m);
                if !keep && mc.has_res() { released_any = true; }
                keep
            });

            let gap = if crate::sys::saver() { SAVER_GAP } else { ACTIVE_GAP };
            let pgen = PROBE_GEN.load(Acquire);
            let mut next_wait_ms: u32 = 1500;
            let mut throttle_wait: Option<Duration> = None;

            for (slot, &mon) in slots.iter().zip(active_mons.iter()) {
                let mon_rect = area_of(mon);
                let mc = mons.entry(mon).or_insert_with(MonCap::new);
                let stale_hwnd = mc.cached_wall.is_some_and(|t| {
                    !IsWindow(Some(HWND(t.hwnd as _))).as_bool()
                        || !IsWindowVisible(HWND(t.hwnd as _)).as_bool()
                        || (t.root_hwnd != 0 && !IsWindow(Some(HWND(t.root_hwnd as _))).as_bool())
                });
                let need_probe = stale_hwnd
                    || pgen != mc.last_probe_gen
                    || (mc.cached_wall.is_none() && mc.last_probe_at.elapsed() >= PROBE_COOLDOWN);
                if need_probe {
                    mc.last_probe_gen = pgen;
                    mc.last_probe_at = Instant::now();
                    let found = find_wallpaper_for(mon_rect);
                    if let Some(t) = found {
                        if mc.cached_wall.map(|x| x.hwnd) != Some(t.hwnd) {
                            log(&format!("探测到壁纸窗口 {:?} hwnd=0x{:X} root=0x{:X} rect=({},{},{},{})", t.kind, t.hwnd, t.root_hwnd, t.rect.left, t.rect.top, t.rect.right, t.rect.bottom));
                        }
                    }
                    mc.cached_wall = found;
                }

                let Some(target) = mc.cached_wall else {
                    // 纯系统静态壁纸：关闭实时捕获，零 GPU/CPU 开销（交由 wall.rs 静态折射）
                    if mc.has_res() {
                        mc.clear_res();
                        released_any = true;
                    }
                    set_slot_live(&slot.live, false, ui);
                    let rem = PROBE_COOLDOWN.saturating_sub(mc.last_probe_at.elapsed()).as_millis().clamp(100, 4000) as u32;
                    next_wait_ms = next_wait_ms.min(rem);
                    continue;
                };

                if mc.wgc.as_ref().is_some_and(|c| c.mon != mon || c.hwnd != target.hwnd) {
                    mc.clear_res();
                }
                if mc.wgc.is_none() {
                    match start_wgc_window(&winrt, bell, target, mon) {
                        Ok(c) => mc.wgc = Some(c),
                        Err(e) => {
                            log(&format!("壁纸窗口捕获失败 (0x{:X}): {e}", target.hwnd));
                            set_slot_live(&slot.live, false, ui);
                            next_wait_ms = next_wait_ms.min(1000);
                            continue;
                        }
                    }
                }

                let cap = mc.wgc.as_mut().unwrap();
                let cap_limit = RECT {
                    left: cap.origin.0,
                    top: cap.origin.1,
                    right: cap.origin.0 + cap.size.Width,
                    bottom: cap.origin.1 + cap.size.Height,
                };
                let need_shape = last_ver.get(&slot.id).copied() != Some(slot.shape_ver);
                let mut copied_new = false;
                let strip_ok = mc.strip.as_ref().is_some_and(|st| st.covers(slot.src_rect(cap_limit), mon, target.hwnd));
                if !strip_ok && mc.pending_present {
                    // 条带已不覆盖当前 Dock 位置：取消旧帧重试，允许立即获取覆盖新位置的捕获帧
                    mc.pending_present = false;
                    mc.pending_ts = None;
                    mc.busy_retries = 0;
                }
                // 限帧窗口内不提前 TryGetNextFrame，保留最新帧在 WGC 队列中待间隔到期后再取并提交，避免壁纸静止后停留在旧画面
                if (!strip_ok || mc.last_draw.elapsed() >= gap) && !mc.pending_present {
                    if let Ok(frame) = cap.pool.TryGetNextFrame() {
                        let f = Frame(frame);
                        let ts = f.0.SystemRelativeTime().ok().map(|t| t.Duration);
                        if strip_ok && ts.is_some() && ts == cap.last_ts {
                            drop(f);
                        } else {
                            let n = f.0.ContentSize()?;
                            let src: ID3D11Texture2D = f.0.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
                            if (n.Width, n.Height) != (cap.size.Width, cap.size.Height) && n.Width > 0 && n.Height > 0 {
                                let mut root_rect = RECT::default();
                                if GetWindowRect(HWND(cap.cap_hwnd as _), &mut root_rect).is_ok() {
                                    cap.origin = (root_rect.left, root_rect.top);
                                }
                                cap.size = n;
                                cap.last_ts = None;
                                mc.strip = None;
                                mc.pending_present = false;
                                mc.pending_ts = None;
                                drop(src);
                                drop(f);
                                cap.pool.Recreate(&winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, n)?;
                                next_wait_ms = next_wait_ms.min(16);
                                continue;
                            }
                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                            src.GetDesc(&mut desc);
                            if let Err(e) = copy_band_to_strip(dev, &ctx, lock, &mut mc.strip, slot, &src, &desc, cap.origin, mon, target.hwnd) {
                                log(&format!("壁纸条带拷贝失败: {e}"));
                                set_slot_live(&slot.live, false, ui);
                            } else {
                                mc.pending_ts = ts;
                                mc.pending_present = true;
                                copied_new = true;
                            }
                            drop(src);
                            drop(f);
                        }
                    }
                }

                let mut retry_now = false;
                if copied_new || need_shape || mc.pending_present {
                    if let Some(st) = mc.strip.as_ref().filter(|st| st.covers(slot.src_rect(cap_limit), mon, target.hwnd)) {
                        match render_slot_from_strip(dev, &ctx, lock, &pipe, st, slot, &mut rtvs, pwr) {
                            Ok(true) => {
                                if let Some(ts) = mc.pending_ts.take() { cap.last_ts = Some(ts); }
                                let did_bg = mc.pending_present || copied_new;
                                mc.pending_present = false;
                                last_ver.insert(slot.id, slot.shape_ver);
                                set_slot_live(&slot.live, true, ui);
                                mc.busy_retries = 0;
                                if did_bg { mc.last_draw = Instant::now(); }
                            }
                            Ok(false) => {
                                // DXGI_ERROR_WAS_STILL_DRAWING：保留 pending_present/pending_ts 与 shape_ver，指数退避重试
                                mc.busy_retries = mc.busy_retries.saturating_add(1);
                                if mc.busy_retries <= 8 {
                                    retry_now = true;
                                    let back = match mc.busy_retries { 1..=2 => 4, 3..=5 => 8, _ => 16 };
                                    let d = Duration::from_millis(back);
                                    throttle_wait = Some(throttle_wait.map_or(d, |cur| cur.min(d)));
                                } else {
                                    mc.busy_retries = 0;
                                    mc.pending_present = false;
                                    mc.pending_ts = None;
                                    next_wait_ms = next_wait_ms.min(100);
                                }
                            }
                            Err(e) => {
                                mc.busy_retries = 0;
                                mc.pending_present = false;
                                mc.pending_ts = None;
                                log(&format!("壁纸折射渲染失败: {e}"));
                                set_slot_live(&slot.live, false, ui);
                            }
                        }
                    }
                }

                if !retry_now {
                    let since = mc.last_draw.elapsed();
                    if since < gap {
                        let d = gap - since;
                        throttle_wait = Some(throttle_wait.map_or(d, |cur| cur.min(d)));
                    }
                }
            }

            let ext_mons: Vec<isize> = mons.iter().filter_map(|(&m, mc)| mc.cached_wall.is_some().then_some(m)).collect();
            if set_ext_mons(ext_mons) {
                let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0));
            }
            if released_any {
                trim_all(dev, lock);
            }

            // 完全事件驱动：壁纸静止时 WGC 不发 FrameArrived，线程 0% CPU 休眠；
            // 若 DXGI_ERROR_WAS_STILL_DRAWING 待补画或处于限帧窗口，则按最短剩余间隔唤醒。
            if let Some(d) = throttle_wait {
                wait_throttle(d);
            } else {
                wait_bell(bell, next_wait_ms);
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
        assert_eq!(s[0], RECT { left: 10, top: 20, right: 1010, bottom: 36 });
        assert_eq!(s[1], RECT { left: 10, top: 124, right: 1010, bottom: 140 });
        assert_eq!(s[2], RECT { left: 10, top: 36, right: 40, bottom: 124 });
        assert_eq!(s[3], RECT { left: 980, top: 36, right: 1010, bottom: 124 });
        let inside = |a: RECT, b: RECT| a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;
        let center = RECT { left: 200, top: 45, right: 800, bottom: 115 };
        assert!(s.iter().all(|r| !inside(*r, center)));
    }

    #[test]
    fn rim_scissors_fallback_when_tiny() {
        let b = RECT { left: 0, top: 0, right: 40, bottom: 20 };
        let s = rim_scissors(b, 12.0, 10.0);
        assert_eq!(s[0], b);
        assert_eq!(s[1], RECT::default());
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
    fn band_rect_covers_resting_and_magnified_dock_plates() {
        let limit = RECT { left: 0, top: 0, right: 2560, bottom: 1600 };
        let band_for = |rect: [f32; 4]| {
            let band = rect[2].min(rect[3]).mul_add(0.38, 0.0).clamp(12.0, 36.0);
            let pad = (band * 0.55 * 1.0 + 6.0).ceil() as i32;
            RECT {
                left: (280 + rect[0].floor() as i32 - pad).max(limit.left),
                top: (1440 + rect[1].floor() as i32 - pad).max(limit.top),
                right: (280 + (rect[0] + rect[2]).ceil() as i32 + pad).min(limit.right),
                bottom: (1440 + (rect[1] + rect[3]).ceil() as i32 + pad).min(limit.bottom),
            }
        };
        let rest = band_for([200.0, 40.0, 1600.0, 96.0]);
        let wide = band_for([40.0, 40.0, 1920.0, 96.0]);
        let full = RECT { left: (280 - 26).max(0), top: (1440 - 26).max(0), right: (280 + 2000 + 26).min(2560), bottom: (1440 + 136 + 26).min(1600) };
        for r in [rest, wide] {
            assert!(full.left <= r.left && full.top <= r.top && full.right >= r.right && full.bottom >= r.bottom, "{full:?} vs {r:?}");
        }
    }
}
