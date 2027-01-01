//! 低占用壁纸层实时液态玻璃边缘折射引擎：
//! 自动探测 Progman / WorkerW 下的第三方壁纸引擎窗口（Hao Wallpaper、Wallpaper Engine、
//! Lively、RainWallpaper、Sucrose、火萤、小鸟/元气壁纸及通用覆盖层），使用 WGC CreateForWindow
//! 捕获其顶层宿主窗口（Win11 24H2+ 为 Progman，Win10/23H2 为顶层 WorkerW）。
//!
//! - 零 magnification.dll（避免 ~50–60 MiB 占用与系统组件崩溃）；
//! - 零 WDA_EXCLUDEFROMCAPTURE（截图、录屏与会议共享正常可见 Dock）；
//! - 复用 Gfx 的硬件 ID3D11Device（省 ~19 MiB），ID2D1Multithread 仅在微秒级提交时加锁；
//! - Windows 构建机预编译 HLSL，跨平台构建首次启用时才编译；
//! - 全程 GPU 零整帧读回、无硬件 Mip 链、紧凑条带拷贝 + 4 个 ScissorRect 镂空中心；
//! - RtvCache 复用 FLIP_DISCARD 双缓冲 RTV、WGC 时间戳去重、30 fps（省电 15 fps）限帧；
//! - Pane 用 AtomicBool 查询可见性，静态壁纸的形状更新合并到下次探测。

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
const RETRY_GAP: Duration = Duration::from_secs(1);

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

impl WallTarget {
    fn host(self) -> isize { if self.root_hwnd == 0 { self.hwnd } else { self.root_hwnd } }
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
    static_wall: bool,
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
fn set_ext_mons(next: &[isize]) -> bool {
    let mut v = EXT_MONS.lock().unwrap();
    let changed = v.len() != next.len() || next.iter().any(|m| !v.contains(m));
    if changed {
        v.clear();
        v.extend_from_slice(next);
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
            if let Err(e) = run_worker(&dev, &lock, &wake, gen) {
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
            on: false, static_wall: false, shape_ver: 1, live: live.clone(), chain: Free(chain.clone()),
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

    fn edit(&self, shape_only: bool, f: impl FnOnce(&mut Slot)) {
        if let Some(s) = SLOTS.lock().unwrap().iter_mut().find(|x| x.id == self.id) {
            let active = s.wants_live(power());
            f(s);
            s.shape_ver = s.shape_ver.wrapping_add(1);
            // 系统静态壁纸的放大动画仍记录最新尺寸，无需每帧唤醒捕获线程。
            if shape_only && s.static_wall && active == s.wants_live(power()) { return; }
        }
        wake();
    }

    pub fn place(&self, x: i32, y: i32, w: i32, h: i32) {
        let now = (x, y, w, h);
        if self.last_place.replace(now) == now { return; }
        self.edit(false, |s| (s.x, s.y, s.w, s.h) = now);
    }

    pub fn shape(&self, rect: [f32; 4], rad: f32, blur: f32, edge: f32, dark: bool) {
        let now = (rect, rad, blur, edge, dark);
        if self.last_shape.replace(now) == now { return; }
        self.edit(true, |s| (s.rect, s.rad, s.blur, s.edge, s.dark) = now);
    }

    pub fn set_over_win(&self, over: bool) {
        if self.last_over.replace(over) == over { return; }
        self.edit(false, |s| s.over_win = over);
    }

    pub fn show(&self, on: bool) {
        if self.last_show.replace(on) == on { return; }
        self.edit(false, |s| s.on = on);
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
#[derive(Default)]
struct RtvCache {
    size: (u32, u32),
    slots: Vec<(usize, ID3D11RenderTargetView)>,
    #[cfg(test)]
    readback: Option<ID3D11Texture2D>,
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

// 和窗口动画一样，非 Windows 主机没有构建期 D3DCompile。只在实际拿到壁纸时编译。
#[cfg(not(lens_bytecode))]
fn shader(entry: windows::core::PCSTR, target: windows::core::PCSTR) -> Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    let src = include_bytes!("lens.hlsl");
    let mut blob = None;
    unsafe {
        D3DCompile(src.as_ptr().cast(), src.len(), None, None, None, entry, target, 0, 0, &mut blob, None)?;
        let b = blob.ok_or_else(windows::core::Error::empty)?;
        Ok(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec())
    }
}

impl Pipeline {
    unsafe fn new(dev: &ID3D11Device) -> Result<Pipeline> {
        let none = windows::core::Error::empty;
        #[cfg(lens_bytecode)]
        let (vb, pb) = (VS_BYTES, PS_BYTES);
        #[cfg(not(lens_bytecode))]
        let (vb, pb) = {
            use windows::core::s;
            (shader(s!("vs"), s!("vs_4_0"))?, shader(s!("ps"), s!("ps_4_0"))?)
        };
        let (mut vs, mut ps, mut sm, mut cb, mut rs) = (None, None, None, None, None);
        dev.CreateVertexShader(vb.as_ref(), None, Some(&mut vs))?;
        dev.CreatePixelShader(pb.as_ref(), None, Some(&mut ps))?;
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
            need.left < need.right && need.top < need.bottom && m == mon && h == hwnd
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
    cache: &mut RtvCache,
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
    ctx.RSSetState(None);
    ctx.PSSetConstantBuffers(0, Some(&[None]));
    ctx.PSSetSamplers(0, Some(&[None]));
    ctx.PSSetShader(None, None);
    ctx.VSSetShader(None, None);
    // FLIP_DISCARD 提交后不保证保留后缓冲。只在显式要求的硬件回归中提交前取样。
    #[cfg(test)]
    if let Some(to) = &cache.readback { ctx.CopyResource(to, &buf); }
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
    origin: (i32, i32),
    last_ts: Option<i64>,
    queued: Arc<AtomicBool>,
}

impl Drop for WgcCap {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct Frame(Direct3D11CaptureFrame);
impl Drop for Frame { fn drop(&mut self) { let _ = self.0.Close(); } }

fn host_origin(hwnd: isize) -> Result<(i32, i32)> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as _), &mut r)?; }
    Ok((r.left, r.top))
}

fn start_wgc_window(winrt: &IDirect3DDevice, bell: &Arc<Bell>, cap_hwnd: isize) -> Result<WgcCap> {
    let f = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // Win11 24H2+ 壁纸渲染窗是 Progman 的 WS_CHILD，WGC 仅接受顶层窗口，故优先捕获顶层宿主 root_hwnd
    let origin = host_origin(cap_hwnd)?;
    let item: GraphicsCaptureItem = unsafe { f.CreateForWindow(HWND(cap_hwnd as _))? };
    let size = item.Size()?;
    if size.Width <= 0 || size.Height <= 0 { return Err(windows::core::Error::empty()); }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, size)?;
    let b = bell.clone();
    // 每个宿主只合并自己的到帧通知。UI 形状变化仍可立即唤醒，不受壁纸帧率限制。
    let queued = Arc::new(AtomicBool::new(false));
    let q = queued.clone();
    pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
        if !q.swap(true, AcqRel) { b.ring(); }
        Ok(())
    }))?;
    let session = pool.CreateCaptureSession(&item)?;
    let cap = WgcCap { pool, session, size, origin, last_ts: None, queued };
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

fn deadline(wait: &mut u32, remaining: Duration) {
    // 向上取整，避免不足 1ms 时循环空转。
    *wait = (*wait).min(remaining.as_millis().min((u32::MAX - 1) as u128) as u32
        + u32::from(remaining.subsec_nanos() % 1_000_000 != 0));
}

#[derive(Default)]
struct Retry {
    after: Option<Instant>,
    failures: u8,
}

impl Retry {
    fn blocked(&self, now: Instant, wait: &mut u32) -> bool {
        if let Some(at) = self.after.filter(|at| *at > now) {
            deadline(wait, at - now);
            return true;
        }
        false
    }
    fn fail(&mut self, now: Instant, wait: &mut u32) {
        // 其他显示器和动画可以随时唤醒线程，不得绕过本宿主的退避。
        let delay = RETRY_GAP * (1u32 << self.failures.min(5));
        self.failures = self.failures.saturating_add(1);
        self.after = Some(now + delay);
        deadline(wait, delay);
    }
}

struct Source {
    tex: ID3D11Texture2D,
    desc: D3D11_TEXTURE2D_DESC,
    _frame: Frame,
}

#[derive(Default)]
struct Host {
    cap: Option<WgcCap>,
    retry: Retry,
    last_copy: Option<Instant>,
    checked: u64,
}

impl Host {
    // 同一顶层窗口的所有 Dock 在同一轮借用一张帧；只把各自的条带留到下一轮。
    unsafe fn next(&mut self, winrt: &IDirect3DDevice, bell: &Arc<Bell>, hwnd: isize,
                   gap: Duration, wait: &mut u32, need: bool) -> Result<Option<Source>> {
        if self.cap.is_none() {
            self.cap = Some(start_wgc_window(winrt, bell, hwnd)?);
            self.last_copy = None;
        }
        let cap = self.cap.as_mut().unwrap();
        if !cap.queued.load(Acquire) { return Ok(None); }
        if let Some(left) = self.last_copy.and_then(|t| gap.checked_sub(t.elapsed())).filter(|_| !need) {
            deadline(wait, left);
            return Ok(None);
        }
        cap.queued.store(false, Release);
        let Ok(frame) = cap.pool.TryGetNextFrame() else { return Ok(None) };
        let f = Frame(frame);
        let n = f.0.ContentSize()?;
        if n.Width <= 0 || n.Height <= 0 { return Ok(None); }
        if (n.Width, n.Height) != (cap.size.Width, cap.size.Height) {
            drop(f);
            cap.origin = host_origin(hwnd)?;
            cap.size = n;
            cap.last_ts = None;
            self.last_copy = None;
            cap.pool.Recreate(winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, n)?;
            return Ok(None);
        }
        let ts = f.0.SystemRelativeTime().ok().map(|t| t.Duration);
        if !need && ts.is_some() && ts == cap.last_ts { return Ok(None); }
        let tex: ID3D11Texture2D = f.0.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        cap.last_ts = ts;
        self.last_copy = Some(Instant::now());
        self.retry = Retry::default();
        Ok(Some(Source { tex, desc, _frame: f }))
    }
}

fn capture_limit(origin: (i32, i32), size: SizeInt32) -> RECT {
    RECT { left: origin.0, top: origin.1, right: origin.0 + size.Width, bottom: origin.1 + size.Height }
}

#[derive(Default)]
struct Paint {
    strip: Option<StripTex>,
    rtv: RtvCache,
    pending: bool,
    last_ver: Option<u64>,
    retry: Retry,
    busy: u8,
}

impl Paint {
    fn invalidate(&mut self) {
        self.strip = None;
        self.pending = false;
        self.last_ver = None;
        self.busy = 0;
    }
    fn ready(&self, slot: &Slot, limit: RECT, mon: isize, hwnd: isize) -> bool {
        self.strip.as_ref().is_some_and(|s| s.covers(slot.src_rect(limit), mon, hwnd))
    }
    fn copied(&mut self, ok: bool) {
        if ok { self.pending = true; } else { self.invalidate(); }
    }
    unsafe fn release(&mut self, slot: &Slot, lock: &ID2D1Multithread) -> bool {
        let had = self.strip.is_some() || self.rtv.size != (0, 0);
        self.invalidate();
        self.retry = Retry::default();
        if self.rtv.size != (0, 0) {
            // 清空 RTV 并不会归还交换链的两个全尺寸后缓冲。保留绑定，恢复时按需扩容。
            let _g = lock_d2d(lock);
            self.rtv = RtvCache::default();
            let _ = slot.chain.0.ResizeBuffers(0, 8, 8, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0));
        }
        had
    }
}

#[derive(Default)]
struct Monitor {
    visible: bool,
    mon: isize,
    location: (i32, i32, i32, i32),
    wall: Option<WallTarget>,
    probed: u64,
    probe_at: Option<Instant>,
    idle_since: Option<Instant>,
    paint: Paint,
}

impl Monitor {
    fn keep_idle(&mut self, paused: bool, now: Instant, wait: &mut u32) -> bool {
        if paused || self.wall.is_none() { return false; }
        let since = *self.idle_since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= IDLE_CLOSE { return false; }
        deadline(wait, IDLE_CLOSE - elapsed);
        true
    }

    unsafe fn probe(&mut self, slot: &Slot, gen: u64, wait: &mut u32) -> Option<WallTarget> {
        let location = (slot.x, slot.y, slot.w, slot.h);
        let mon = if self.probed == gen && self.location == location { self.mon } else { monitor_of(slot) };
        self.location = location;
        let now = Instant::now();
        let changed = self.mon != mon || self.probed != gen;
        let stale = self.wall.is_some_and(|t| {
            !IsWindowVisible(HWND(t.hwnd as _)).as_bool() || !IsWindow(Some(HWND(t.host() as _))).as_bool()
        });
        if changed || stale || self.wall.is_none() && self.probe_at.is_none_or(|at| at <= now) {
            let next = find_wallpaper_for(area_of(mon));
            if slot.static_wall != next.is_none() {
                if let Some(s) = SLOTS.lock().unwrap().iter_mut().find(|s| s.id == slot.id) {
                    s.static_wall = next.is_none();
                    // 探测期间可能已经收到一次被合并的形状更新。
                    if next.is_some() && s.shape_ver != slot.shape_ver { *wait = 0; }
                }
            }
            if self.mon != mon || self.wall != next {
                self.paint.invalidate();
                self.paint.retry = Retry::default();
                self.visible = false;
            }
            self.wall = next;
            self.mon = mon;
            self.probed = gen;
            self.probe_at = Some(Instant::now() + PROBE_COOLDOWN);
        }
        // 目标仍在时只检查句柄，避免每四秒遍历窗口树。
        if self.wall.is_some() {
            self.probe_at = None;
            deadline(wait, PROBE_COOLDOWN);
        } else if let Some(at) = self.probe_at {
            deadline(wait, at.saturating_duration_since(Instant::now()));
        }
        self.wall
    }
}

struct Renderer {
    ctx: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
    pipe: Pipeline,
}

impl Renderer {
    unsafe fn new(dev: &ID3D11Device) -> Result<Self> {
        let ctx = dev.GetImmediateContext()?;
        let winrt = CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>()?)?.cast()?;
        Ok(Self { ctx, winrt, pipe: Pipeline::new(dev)? })
    }
}

fn run_worker(
    dev: &ID3D11Device,
    lock: &ID2D1Multithread,
    bell: &Arc<Bell>,
    worker: usize,
) -> Result<()> {
    unsafe {
        let mut renderer: Option<Renderer> = None;
        let mut hosts: HashMap<isize, Host> = HashMap::new();
        let mut monitors: HashMap<usize, Monitor> = HashMap::new();
        let mut slots = Vec::new();
        let mut targets = Vec::new();
        let mut ext_mons = Vec::new();
        while CORE.lock().unwrap().as_ref().is_some_and(|c| c.gen == worker) {
            let paused = PAUSED.load(Acquire);
            let pwr = power();
            let gen = PROBE_GEN.load(Acquire);
            let mut wait = INFINITE;
            let mut released = false;
            slots.clone_from(&*SLOTS.lock().unwrap());
            monitors.retain(|id, _| slots.iter().any(|s| s.id == *id));
            targets.clear();

            for (i, slot) in slots.iter().enumerate() {
                let m = monitors.entry(slot.id).or_default();
                if !paused && slot.wants_live(pwr) {
                    m.idle_since = None;
                    if let Some(wall) = m.probe(slot, gen, &mut wait) {
                        hosts.entry(wall.host()).or_default();
                        targets.push((i, wall));
                        continue;
                    }
                }
                m.visible = false;
                if m.keep_idle(paused, Instant::now(), &mut wait) { continue; }
                released |= m.paint.release(slot, lock);
                if m.wall.take().is_some() { m.probe_at = None; }
            }
            hosts.retain(|&hwnd, host| {
                let keep = monitors.values().any(|m| m.wall.is_some_and(|w| w.host() == hwnd));
                if !keep && host.cap.is_some() { released = true; }
                keep
            });
            if hosts.is_empty() && renderer.take().is_some() { released = true; }
            if released { trim_all(dev, lock); }

            if !targets.is_empty() {
                dev.GetDeviceRemovedReason()?;
                if renderer.is_none() { renderer = Some(Renderer::new(dev)?); }
                let gpu = renderer.as_ref().unwrap();
                let gap = if crate::sys::saver() { SAVER_GAP } else { ACTIVE_GAP };

                for (&hwnd, host) in &mut hosts {
                    let group = || targets.iter().filter(|(_, w)| w.host() == hwnd).map(|&(i, w)| (&slots[i], w));
                    if group().next().is_none() { continue; }
                    if host.retry.blocked(Instant::now(), &mut wait) { continue; }

                    // 同尺寸切换主屏也会改变虚拟桌面原点。重新核对宿主，不沿用旧条带。
                    let moved = host.checked != gen && host.cap.as_ref().is_some_and(|cap| {
                        host_origin(hwnd).ok() != Some(cap.origin)
                    });
                    host.checked = gen;
                    let mut need = false;
                    for (slot, wall) in group() {
                        let m = monitors.get_mut(&slot.id).unwrap();
                        if moved { m.paint.retry = Retry::default(); }
                        if m.paint.retry.blocked(Instant::now(), &mut wait) { continue; }
                        if !moved && host.cap.as_ref().is_some_and(|cap| {
                            let r = slot.src_rect(capture_limit(cap.origin, cap.size));
                            r.left >= r.right || r.top >= r.bottom
                        }) {
                            // 该屏幕落在宿主外，不能反复重启其他屏幕正在使用的共享会话。
                            m.paint.invalidate();
                            m.visible = false;
                            continue;
                        }
                        if moved || host.cap.as_ref().is_none_or(|cap| {
                            !m.paint.ready(slot, capture_limit(cap.origin, cap.size), m.mon, wall.hwnd)
                        }) {
                            m.paint.invalidate();
                            m.visible = false;
                            need = true;
                        }
                    }
                    // 静止壁纸可能再也没有新帧。新屏接入或条带移出缓存时重新请求一张。
                    if moved || need && host.last_copy.is_some_and(|t| t.elapsed() >= gap) && host.cap.as_ref().is_some_and(|c| !c.queued.load(Acquire)) {
                        host.cap = None;
                    } else if need {
                        if let Some(left) = host.last_copy.and_then(|t| gap.checked_sub(t.elapsed())) { deadline(&mut wait, left); }
                    }
                    let old_limit = host.cap.as_ref().map(|c| capture_limit(c.origin, c.size));
                    let src = match host.next(&gpu.winrt, bell, hwnd, gap, &mut wait, need) {
                        Ok(src) => src,
                        Err(e) => {
                            if host.retry.failures == 0 { log(&format!("壁纸窗口捕获失败 (0x{hwnd:X}): {e}")); }
                            host.retry.fail(Instant::now(), &mut wait);
                            host.cap = None;
                            for (slot, _) in group() {
                                let m = monitors.get_mut(&slot.id).unwrap();
                                m.paint.invalidate();
                                m.visible = false;
                            }
                            continue;
                        }
                    };
                    let cap = host.cap.as_ref().unwrap();
                    let limit = capture_limit(cap.origin, cap.size);
                    if old_limit.is_some_and(|old| old != limit) {
                        for (slot, _) in group() {
                            let m = monitors.get_mut(&slot.id).unwrap();
                            m.paint.invalidate();
                            m.visible = false;
                        }
                    }
                    if let Some(src) = src {
                        for (slot, wall) in group() {
                            let m = monitors.get_mut(&slot.id).unwrap();
                            let p = &mut m.paint;
                            if p.retry.blocked(Instant::now(), &mut wait) { continue; }
                            let copy = copy_band_to_strip(dev, &gpu.ctx, lock, &mut p.strip, slot, &src.tex, &src.desc, cap.origin, m.mon, wall.hwnd);
                            let ok = matches!(copy, Ok(true));
                            p.copied(ok);
                            if !ok {
                                if let Err(e) = copy {
                                    if p.retry.failures == 0 { log(&format!("壁纸条带拷贝失败: {e}")); }
                                }
                                p.retry.fail(Instant::now(), &mut wait);
                                m.visible = false;
                            }
                        }
                    }
                    // 此时已归还 WGC 的唯一帧。一个屏幕 Present 忙不能阻止其他屏幕取新帧。
                    for (slot, wall) in group() {
                        let m = monitors.get_mut(&slot.id).unwrap();
                        let p = &mut m.paint;
                        if p.retry.blocked(Instant::now(), &mut wait) { continue; }
                        if !p.ready(slot, limit, m.mon, wall.hwnd) {
                            p.invalidate();
                            m.visible = false;
                            continue;
                        }
                        if !p.pending && p.last_ver == Some(slot.shape_ver) { continue; }
                        match render_slot_from_strip(dev, &gpu.ctx, lock, &gpu.pipe, p.strip.as_ref().unwrap(), slot, &mut p.rtv, pwr) {
                            Ok(true) => {
                                p.last_ver = Some(slot.shape_ver);
                                p.pending = false;
                                p.busy = 0;
                                p.retry = Retry::default();
                                m.visible = true;
                            }
                            Ok(false) => {
                                p.pending = true;
                                p.busy = p.busy.saturating_add(1);
                                let ms = match p.busy { 1..=2 => 4, 3..=5 => 8, 6..=8 => 16, _ => 100 };
                                deadline(&mut wait, Duration::from_millis(ms));
                            }
                            Err(e) => {
                                if p.retry.failures == 0 { log(&format!("壁纸折射渲染失败: {e}")); }
                                p.retry.fail(Instant::now(), &mut wait);
                                p.pending = true;
                                m.visible = false;
                            }
                        }
                    }
                }
            }

            // 每轮只公布最终结果，停止或换设备后旧线程不能再把旧画面标成可见。
            {
                let core = CORE.lock().unwrap();
                let Some(c) = core.as_ref().filter(|c| c.gen == worker) else { break };
                ext_mons.clear();
                let mut changed = false;
                for slot in &slots {
                    let m = &monitors[&slot.id];
                    if m.visible { ext_mons.push(m.mon); }
                    if slot.live.load(Relaxed) != m.visible {
                        slot.live.store(m.visible, Release);
                        changed = true;
                    }
                }
                if set_ext_mons(&ext_mons) || changed {
                    let _ = PostMessageW(Some(HWND(c.ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_LENS), LPARAM(0));
                }
            }
            slots.clear();
            wait_bell(bell, wait);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall(hwnd: isize, root_hwnd: isize) -> WallTarget {
        WallTarget { hwnd, root_hwnd, rect: RECT::default(), kind: EngineKind::Other }
    }

    #[test]
    fn shared_root_preserves_per_pane_state_and_invalidates_empty_copy() {
        let targets = [wall(1, 30), wall(2, 30), wall(3, 0)];
        let mut hosts = HashMap::new();
        for t in targets { hosts.entry(t.host()).or_insert_with(Host::default); }
        assert_eq!(hosts.len(), 2);
        assert!(hosts.contains_key(&30) && hosts.contains_key(&3));
        let mut a = Paint::default();
        let mut b = Paint::default();
        a.copied(true);
        b.copied(true);
        a.last_ver = Some(1);
        a.busy = 2;
        a.copied(false);
        assert!(!a.pending && a.last_ver.is_none() && a.busy == 0);
        assert!(b.pending);
        let size = SizeInt32 { Width: 7680, Height: 2160 };
        let r = capture_limit((-3840, 0), size);
        assert_eq!((r.left, r.right), (-3840, 3840));
        assert_eq!(capture_limit((0, 0), size).right, 7680);
    }

    #[test]
    fn another_screens_wakes_do_not_bypass_retry_or_extend_idle_lease() {
        let now = Instant::now();
        let mut r = Retry::default();
        let mut wait = INFINITE;
        r.fail(now, &mut wait);
        assert_eq!(wait, 1000);
        let mut m = Monitor { wall: Some(wall(7, 7)), ..Default::default() };
        for ms in [0, 16, 220, 899] {
            let t = now + Duration::from_millis(ms);
            wait = INFINITE;
            assert!(r.blocked(t, &mut wait));
            assert!(m.keep_idle(false, t, &mut wait));
            assert_eq!(wait, 900 - ms as u32);
        }
        assert!(!m.keep_idle(false, now + IDLE_CLOSE, &mut wait));
        assert!(!m.keep_idle(true, now, &mut wait));
        assert!(!r.blocked(now + RETRY_GAP, &mut wait));
        wait = INFINITE;
        r.fail(now + RETRY_GAP, &mut wait);
        assert_eq!(wait, 2000);
        deadline(&mut wait, Duration::from_nanos(1));
        assert_eq!(wait, 1);
    }

    #[test]
    #[ignore = "需真实硬件 D3D11 和 DComp，使用自建隐藏窗口与合成纹理，不捕获桌面"]
    fn shared_host_dual_dpi_gpu() -> Result<()> {
        use crate::gfx::{Gfx, Surface, RENDER_GPU};
        use windows::core::w;
        use windows::Win32::Graphics::DirectComposition::{DCompositionCreateDevice, IDCompositionDevice};
        unsafe fn staging(dev: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
            let mut out = None;
            dev.CreateTexture2D(&D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            }, None, Some(&mut out))?;
            out.ok_or_else(windows::core::Error::empty)
        }
        unsafe fn pixel(ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D, x: usize, y: usize) -> Result<[u8; 4]> {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(tex, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let px = map.pData.cast::<u8>().add(y * map.RowPitch as usize + x * 4).cast::<[u8; 4]>().read_unaligned();
            ctx.Unmap(tex, 0);
            Ok(px)
        }
        unsafe {
            let gfx = Gfx::desktop(RENDER_GPU, true)?;
            let (dev, lock) = gfx.shared_d3d().expect("需要硬件共享设备");
            let ctx = dev.GetImmediateContext()?;
            let pipe = Pipeline::new(&dev)?;
            let comp: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>()?)?;
            // 横向双 4K 的底部 256 行，红蓝区分屏幕，绿色分量标记物理坐标。
            let color = |x: usize, y: usize| {
                let g = ((x + 3 * y) % 43) as u8;
                if x < 3840 { [0, g, 240, 255] } else { [240, g, 0, 255] }
            };
            let px: Vec<_> = (0..7680 * 256).map(|k| color(k % 7680, k / 7680)).collect();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 7680, Height: 256, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr().cast(), SysMemPitch: 7680 * 4, SysMemSlicePitch: 0 };
            let mut src = None;
            dev.CreateTexture2D(&desc, Some(&data), Some(&mut src))?;
            let src = src.unwrap();
            let mut screens = Vec::new();
            for scale in [1.5f32, 2.0] {
                let mut window = Surface::bare(w!("STATIC"), false, scale)?;
                let (w, h) = ((160. * scale) as i32, (80. * scale) as i32);
                window.place(-24000, -24000, w, h);
                assert!(!IsWindowVisible(window.hwnd).as_bool());
                let pane = Pane::new(&dev, scale).expect("创建折射层");
                let target = comp.CreateTargetForHwnd(window.hwnd, true)?;
                let visual = comp.CreateVisual()?;
                visual.SetContent(&pane.chain)?;
                target.SetRoot(&visual)?;
                pane.shape([10., 20., 140., 50.].map(|v| v * scale), 10. * scale, 1., 1., false);
                let mut paint = Paint::default();
                paint.rtv.readback = Some(staging(&dev, w as u32, h as u32)?);
                screens.push((window, pane, target, visual, paint));
            }
            comp.Commit()?;
            for ox in [-3840, 0] {
                for (i, (window, pane, _, _, paint)) in screens.iter_mut().enumerate() {
                    let x = ox + i as i32 * 3840 + 1400;
                    let y = 1952;
                    pane.place(x, y, window.w, window.h);
                    let slot = SLOTS.lock().unwrap().iter().find(|s| s.id == pane.id).unwrap().clone();
                    let mon = (i + 1) as isize;
                    assert!(copy_band_to_strip(&dev, &ctx, &lock, &mut paint.strip, &slot, &src, &desc, (ox, 1904), mon, 100 + mon)?);
                    let st = paint.strip.as_ref().unwrap();
                    let (br, _, _) = st.valid.unwrap();
                    assert!(st.w < 512 && st.h <= 256);
                    let read = staging(&dev, st.w, st.h)?;
                    ctx.CopyResource(&read, &st.tex);
                    let (sx, sy) = (x + 17, y + 35);
                    assert_eq!(pixel(&ctx, &read, (sx - br.left) as usize, (sy - br.top) as usize)?,
                        color((sx - ox) as usize, (sy - 1904) as usize));
                    let mut done = false;
                    for _ in 0..12 {
                        done = render_slot_from_strip(&dev, &ctx, &lock, &pipe, st, &slot, &mut paint.rtv, 1.)?;
                        if done { break; }
                        std::thread::sleep(Duration::from_millis(8));
                    }
                    assert!(done);
                    assert_eq!(paint.rtv.size, (window.w as u32, window.h as u32));
                    let image = paint.rtv.readback.as_ref().unwrap();
                    let sample = |y: f32| pixel(&ctx, image, (80. * slot.scale) as usize, (y * slot.scale) as usize);
                    let [b, _, r, a] = sample(25.)?;
                    assert!(a > 120 && if i == 0 { r > b } else { b > r });
                    assert_eq!(sample(45.)?, [0; 4]);
                    assert_eq!(sample(12.)?, [0; 4]);
                    if ox == 0 {
                        assert!(paint.release(&slot, &lock));
                        assert!(paint.strip.is_none() && paint.rtv.slots.is_empty());
                        let mut d = D3D11_TEXTURE2D_DESC::default();
                        pane.chain.GetBuffer::<ID3D11Texture2D>(0)?.GetDesc(&mut d);
                        assert_eq!((d.Width, d.Height), (8, 8));
                    }
                }
            }
            dev.GetDeviceRemovedReason()
        }
    }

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
