//! 用真实的插件宿主和绘制进程验证空闲与恢复。由 tests/resident_perf.py 启动独立测试进程。
use super::*;
use crate::gfx::{rgba, Surface, R};
use std::cell::OnceCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLIENTS: [&str; 4] = ["clock", "weather", "search", "audio"];

// 隐藏 ctl 的窗口过程不启动主程序。在这里识别真实的插件通知，其余消息照常分发。
fn pump(ui: isize, ms: u32) -> bool {
    let mut ready = false;
    unsafe {
        assert_ne!(MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE), WAIT_FAILED);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            ready |= ui != 0 && msg.hwnd.0 as isize == ui && msg.message == crate::WM_NOTE && msg.wParam.0 == crate::NOTE_PLUGIN;
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    ready
}

fn mixed_ops() -> Vec<crate::canvas::Op> {
    use std::fmt::Write;
    let mut s = String::new();
    for i in 0..12 {
        let y = i * 32;
        let color = ["ff0000", "00ff00", "0000ff", "ffff00"][i % 4];
        write!(s, "rect 8 {} 368 24 6 #{color};circle 24 {} 8 #ffffff;", y + 4, y + 16).unwrap();
    }
    crate::canvas::parse(&s)
}

fn paint(link: &mut Link, id: &str, ticket: u64, mixed: Option<&OnceCell<u64>>) -> u128 {
    let req = crate::raster::Request {
        ticket, size: [384., 384.], zoom: 1., scale: 2., ink: 0,
        ops: if mixed.is_some() { mixed_ops() } else { crate::canvas::parse("rect 0 0 384 384 0 #ff0000") },
    };
    let data = serde_json::to_string(&req).unwrap();
    let message = format!(r#"{{"t":"paint","id":"{id}","data":{data}}}"#);
    let start = Instant::now();
    assert_eq!(link.workers[id].tx.as_ref().unwrap().paint_queue().send(&message), Fed::New);
    loop {
        if link.ui != 0 {
            let left = Duration::from_secs(10).saturating_sub(start.elapsed());
            assert!(!left.is_zero(), "plugin {id} notification timed out");
            if !pump(link.ui, left.as_millis().max(1) as u32) { continue; }
        }
        for m in link.take() {
            if let What::Pixels(f) = m.what {
                let elapsed = start.elapsed().as_micros();
                assert_eq!((&m.id[..], f.ticket, f.w, f.h), (id, ticket, 768, 768));
                assert_eq!(f.pixels.len(), 768 * 768 * 4);
                if let Some(reference) = mixed {
                    let colors = [[0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255], [0, 255, 255, 255]];
                    let pixel = |x: usize, y: usize| &f.pixels[(y * 768 + x) * 4..][..4];
                    for i in 0..12 {
                        assert_eq!(pixel(384, i * 64 + 32), colors[i % 4]);
                        assert_eq!(pixel(48, i * 64 + 32), [255; 4]);
                        assert_eq!(pixel(384, i * 64 + 2), [0; 4]);
                    }
                    let mut h = DefaultHasher::new();
                    f.pixels.hash(&mut h);
                    let hash = h.finish();
                    assert_eq!(*reference.get_or_init(|| hash), hash, "{id} ticket {ticket}");
                } else {
                    assert!(f.pixels.chunks_exact(4).all(|p| p == [0, 0, 255, 255]));
                }
                return elapsed;
            }
            assert!(!matches!(m.what, What::Dead | What::Err(..)), "{m:?}");
        }
        assert!(start.elapsed() < Duration::from_secs(10), "plugin {id} timed out");
        if link.ui == 0 { std::thread::sleep(Duration::from_millis(1)); }
    }
}

#[test]
#[ignore = "需要 Windows 硬件绘制和独立测试宿主。由 tests/resident_perf.py 在隔离目录运行"]
fn resident_group() {
    let (mut a, controls) = crate::app::switcher_bench::init_bench();
    assert_eq!(a.g.kind, crate::gfx::RENDER_GPU);
    let seconds: u64 = std::env::var("DG_IDLE_SECONDS").unwrap().parse().unwrap();
    let plugins = std::env::var_os("DG_IDLE_PANELS").is_some();
    let notify = std::env::var_os("DG_IDLE_NOTIFY").is_some();
    let mixed = std::env::var_os("DG_IDLE_MIXED_PANEL").map(|_| OnceCell::new());
    assert!(plugins || !notify && mixed.is_none());
    let minutes = std::env::var_os("DG_IDLE_MINUTES").is_some();
    let root = std::env::temp_dir().join(format!("resident-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let (width, height, scale) = if std::env::var_os("DG_IDLE_QHD").is_some() {
        (2560, 1440, 1.5)
    } else { (3840, 2160, 2.) };
    a.screen = RECT { left: -24000, top: -24000, right: -24000 + width, bottom: -24000 + height };
    a.scale = scale;
    a.cfg.style = crate::config::SOLID;
    a.cfg.labels = false;
    a.cfg.autohide = false;
    a.cfg.bar_autohide = false;
    a.cfg.previews = false;
    let _wall = std::env::var("DG_IDLE_WALL").ok()
        .map(|path| crate::wall::bench_wall(&path, width, height, a.cfg.dock_bends()));
    println!("DISPLAY {width}x{height} wall={} minutes={minutes}", _wall.is_some());
    a.bar = crate::bar::Bar::new(&a.g, a.scale).unwrap();
    a.bar.surf.shown.set(true);
    a.draw_bar();
    a.dock = crate::dock::Dock::new(&a.g, a.scale).unwrap();
    for i in 0..20 {
        let mut item = crate::dock::Item::pack(vec![]);
        item.k = if i % 2 == 0 { crate::dock::K::Apps } else { crate::dock::K::Prefs };
        item.key = format!("app-{i}");
        a.dock.items.push(item);
    }
    a.layout_dock();
    a.dock.surf.shown.set(true);
    // 允许图标状态与指示点完成入场，避免首帧和稳态帧混在同一次取样里。
    for _ in 0..8 {
        a.dock.step(&a.cfg);
        a.draw_dock();
        std::thread::sleep(Duration::from_millis(16));
    }
    assert_eq!(a.dock.spots().len(), 20);
    for surf in [&a.bar.surf, &a.dock.surf] {
        assert!(!unsafe { IsWindowVisible(surf.hwnd) }.as_bool());
    }
    // 打开并关闭一次普通分层面板，避免只测试空白的绘图设备。
    let mut panel = Surface::bare(crate::SURF_CLASS, false, 2.).unwrap();
    panel.place(-24000, -24000, 920, 1120);
    assert!(panel.draw_hidden(&a.g, 255, |g| g.fill(R::new(0., 0., 460., 560.), 0., rgba(0x123456, 1.))));
    drop(panel);
    let mut link = Link::default();
    let mut pids = vec![std::process::id()];
    if plugins {
        link.layout(crate::layer::test_layout());
        std::fs::write(root.join("panel.js"), "desk.sub('ready');").unwrap();
        let dir = quote(&root.to_string_lossy());
        let rest = format!(r#""dir":{dir},"file":"panel.js","data":{dir},"perms":[],"sets":{{}},"level":11,"lang":"en","api":11"#);
        let mut renderer = None;
        for id in CLIENTS {
            link.launch(false, if notify { controls[0].0 as isize } else { 0 }, id, &rest, &[]).unwrap();
            paint(&mut link, id, 1, mixed.as_ref());
            let wire = link.workers[id].tx.as_ref().unwrap();
            pids.push(wire.child.lock().unwrap().as_ref().unwrap().id());
            let pid = wire.render.as_ref().unwrap().pid.load(std::sync::atomic::Ordering::Acquire);
            assert_ne!(pid, 0);
            assert_eq!(*renderer.get_or_insert(pid), pid);
        }
        pids.push(renderer.unwrap());
    }
    let pixels = |s: &Surface, phase: &str| {
        let mut h = DefaultHasher::new();
        let p = s.test_pixels();
        assert!(p.iter().any(|&c| c != 0));
        if let Some(dir) = std::env::var_os("DG_CANVAS_PIXELS") {
            let name = format!("dock-{phase}-{}x{}.bgra", s.w, s.h);
            std::fs::write(std::path::Path::new(&dir).join(name), &p).unwrap();
        }
        p.hash(&mut h);
        h.finish()
    };
    let dock = pixels(&a.dock.surf, "initial");
    println!("RESIDENT {} {}x{} {dock:016x}", serde_json::to_string(&pids).unwrap(), a.dock.surf.w, a.dock.surf.h);
    std::io::stdout().flush().unwrap();
    // 只运行本进程的隐藏窗口和绘制资源清理，不注册全局钩子、不改系统任务栏和动画设置。
    let start = Instant::now();
    // 整分钟会重画顶栏。沿用原先完全静止的场景，另测顶栏每分钟重画后的驻留量。
    let mut schedule = [8, 30, 60].into_iter().chain((90..seconds).step_by(30).filter(|_| minutes)).peekable();
    let mut bars = Vec::new();
    while start.elapsed().as_secs() < seconds {
        if schedule.peek().is_some_and(|&t| start.elapsed().as_secs() >= t) {
            match schedule.next().unwrap() {
                8 => a.g.relax(),
                t => {
                    a.slim_ui();
                    if minutes && t % 60 == 0 {
                        let at = Instant::now();
                        a.draw_bar();
                        bars.push(at.elapsed().as_micros());
                    }
                }
            }
        }
        let next = schedule.peek().copied().unwrap_or(seconds).min(seconds);
        let ms = Duration::from_secs(next).saturating_sub(start.elapsed()).as_millis().clamp(1, 60000) as u32;
        if pump(link.ui, ms) {
            // Link 合并通知。空闲时也要消费，避免下一帧因为上次通知尚未确认而收不到唤醒。
            for m in link.take() {
                assert!(!matches!(m.what, What::Dead | What::Err(..) | What::Pixels(_)), "{m:?}");
            }
        }
    }
    let start = Instant::now();
    a.draw_dock();
    let wake = start.elapsed().as_micros();
    if minutes { println!("MINUTES {}", serde_json::to_string(&bars).unwrap()); }
    // 同一阶段在版本间比较，首次绘制与恢复绘制可能有不同的指示点状态。
    println!("RESTORED {:016x}", pixels(&a.dock.surf, "resume"));
    assert_eq!(a.dock.spots().len(), 20);
    let resumed: Vec<_> = if plugins { CLIENTS.map(|id| paint(&mut link, id, 2, mixed.as_ref())).into() } else { vec![] };
    if notify { println!("NOTIFIED"); }
    if let Some(hash) = mixed { println!("MIXED {:016x}", hash.get().unwrap()); }
    println!("RESUMED {wake} {}", serde_json::to_string(&resumed).unwrap());
    link.keep(&[]);
    drop(a);
    for h in controls { unsafe { let _ = DestroyWindow(h); } }
}

/// 在隐藏屏上等待每次绘制后的真实窗口回报，避免把排队或丢帧算作加速。
#[test]
#[ignore = "需要 Windows 桌面和 DESKGLAZE_TEST_HOST，在隔离目录运行"]
fn active_layer_roundtrips() {
    use windows::Win32::{Foundation::{CloseHandle, FILETIME}, System::Threading::*};
    fn counters(pid: u32) -> (u64, u64) {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).unwrap();
            let mut ft = [FILETIME::default(); 4];
            let [a,b,k,u] = &mut ft;
            let mut io = IO_COUNTERS::default();
            GetProcessTimes(h, a,b,k,u).unwrap();
            GetProcessIoCounters(h, &mut io).unwrap();
            CloseHandle(h).unwrap();
            let ticks = |t: &FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
            (ticks(k) + ticks(u), io.WriteTransferCount)
        }
    }
    let (app, controls) = crate::app::switcher_bench::init_bench();
    let root = std::env::temp_dir().join(format!("active-layer-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.js"), r#"
        let bars = [];
        for (let i = 0; i < 192; i++) bars.push("rect "+(i*3)+" 5 2 "+(10+i%32)+" 0 #4979de");
        desk.layer("pulse",{x:1,y:10,w:580,h:60,hit:false,draw:bars});
        desk.on("act", e=>{
            bars[0]="rect 0 5 2 "+(10+e.x%32)+" 0 #4979de";
            desk.layer("pulse",{x:e.x,draw:bars});
        });
    "#).unwrap();
    let mut link=Link::default();
    link.layout(crate::layer::test_layout());
    let dir=quote(&root.to_string_lossy());
    let rest=format!(r#""dir":{dir},"file":"main.js","data":{dir},"perms":["layer"],"sets":{{}},"level":11,"lang":"en","api":11"#);
    link.launch(true,controls[0].0 as isize,"bars",&rest,&[]).unwrap();
    let wait=|link:&mut Link,x:u32| {
        let t=Instant::now();
        loop {
            assert!(t.elapsed()<Duration::from_secs(8),"layer x={x}");
            if !pump(link.ui,250) { continue; }
            for m in link.take() {
                assert!(!matches!(m.what,What::Dead|What::Err(..)), "{m:?}");
                if matches!(m.what,What::Desktop(crate::layer::Notice::Windows(ref v)) if v.len()==1 && v[0].shown && v[0].at.0 == x as f32) { return; }
            }
        }
    };
    wait(&mut link,1);
    let wire=link.workers["bars"].tx.as_ref().unwrap();
    let pids=[std::process::id(),wire.child.lock().unwrap().as_ref().unwrap().id(),
        wire.render.as_ref().unwrap().pid.load(std::sync::atomic::Ordering::Acquire)];
    let tick=|link:&mut Link,x:u32| {
        link.event("bars","act",&format!(r#"{{"x":{x}}}"#));
        wait(link,x);
    };
    for x in 2..=21 { tick(&mut link,x); }
    let mut times=Vec::with_capacity(360);
    let before=pids.map(counters);
    for x in 22..=381 {
        let t=Instant::now();
        tick(&mut link,x);
        times.push(t.elapsed().as_micros() as u64);
    }
    let after=pids.map(counters);
    let delta:Vec<_>=after.iter().zip(before).map(|(a,b)| (a.0-b.0,a.1-b.1)).collect();
    println!("ACTIVE {}",serde_json::json!({"times_us":times,"cpu_100ns_write_bytes":delta}));
    link.keep(&[]);
    drop(app);
    for h in controls { unsafe { let _ = DestroyWindow(h); } }
}
