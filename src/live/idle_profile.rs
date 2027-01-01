//! 用真实的插件宿主和绘制进程验证空闲与恢复。由 tests/resident_perf.py 启动独立测试进程。
use super::*;
use crate::gfx::{rgba, Surface, R};
use std::hash::{DefaultHasher, Hash, Hasher};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLIENTS: [&str; 4] = ["clock", "weather", "search", "audio"];

fn paint(link: &mut Link, id: &str, ticket: u64) -> u128 {
    let req = crate::raster::Request {
        ticket, size: [384., 384.], zoom: 1., scale: 2., ink: 0,
        ops: crate::canvas::parse("rect 0 0 384 384 0 #ff0000"),
    };
    let data = serde_json::to_string(&req).unwrap();
    let message = format!(r#"{{"t":"paint","id":"{id}","data":{data}}}"#);
    let start = Instant::now();
    assert_eq!(link.workers[id].tx.as_ref().unwrap().paint_queue().send(&message), Fed::New);
    loop {
        for m in link.take() {
            if let What::Pixels(f) = m.what {
                let elapsed = start.elapsed().as_micros();
                assert_eq!((&m.id[..], f.ticket, f.w, f.h), (id, ticket, 768, 768));
                assert_eq!(f.pixels.len(), 768 * 768 * 4);
                assert!(f.pixels.chunks_exact(4).all(|p| p == [0, 0, 255, 255]));
                return elapsed;
            }
            assert!(!matches!(m.what, What::Dead | What::Err(..)), "{m:?}");
        }
        assert!(start.elapsed() < Duration::from_secs(10), "plugin {id} timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "需要 Windows 硬件绘制和独立测试宿主。由 tests/resident_perf.py 在隔离目录运行"]
fn resident_group() {
    let (mut a, controls) = crate::app::switcher_bench::init_bench();
    assert_eq!(a.g.kind, crate::gfx::RENDER_GPU);
    let seconds: u64 = std::env::var("DG_IDLE_SECONDS").unwrap().parse().unwrap();
    let plugins = std::env::var_os("DG_IDLE_PANELS").is_some();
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
            link.launch(false, 0, id, &rest, &[]).unwrap();
            paint(&mut link, id, 1);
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
                    a.g.slim();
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
        unsafe {
            MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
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
    let resumed: Vec<_> = if plugins { CLIENTS.map(|id| paint(&mut link, id, 2)).into() } else { vec![] };
    println!("RESUMED {wake} {}", serde_json::to_string(&resumed).unwrap());
    link.keep(&[]);
    drop(a);
    for h in controls { unsafe { let _ = DestroyWindow(h); } }
}
