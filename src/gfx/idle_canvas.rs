//! 可原样复制到旧版 gfx 的隐藏窗口基准。单独运行，不与其他 GPU 测试争用设备。
#![cfg(not(feature = "shot"))]

use super::*;
use std::hash::{DefaultHasher, Hasher};
use std::time::{Duration, Instant};
use windows::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};

fn surface((w, h, scale): (i32, i32, f32)) -> Surface {
    let mut s = Surface::bare(w!("STATIC"), false, scale).unwrap();
    s.place(0, 0, w, h);
    s
}

fn render(g: &Gfx, surfaces: &[Surface], frame: usize) {
    for s in surfaces {
        let r = R::new(0., 0., s.w as f32 / s.scale, s.h as f32 / s.scale);
        assert!(s.draw_hidden(g, 255, |g| {
            g.fill(r, 0., rgba(0x124578, 1.));
            g.fill_grad(r.inset(3.), 9., 33., &[(0., rgba(0x303040, 0.8)), (1., rgba(0xa0c0e0, 0.7))]);
            g.stroke(r.inset(5.), 7., rgba(0xffffff, 0.6), 1.);
            g.circle(16. + (frame % 8) as f32, 16., 6., rgba(0x44cc88, 1.));
        }));
    }
}

// 在定时区间外直接读取 DIB，避免分配另一份整屏像素干扰内存采样。
fn digest(surfaces: &[Surface]) -> u64 {
    let mut out = DefaultHasher::new();
    for s in surfaces {
        assert!(!unsafe { IsWindowVisible(s.hwnd).as_bool() });
        assert!(s.bits(|px, (w, h)| {
            assert_eq!(px[..4], [120, 69, 18, 255]);
            assert_eq!(px[px.len() - 4..], [120, 69, 18, 255]);
            out.write_i32(w);
            out.write_i32(h);
            out.write(px);
        }));
    }
    out.finish()
}

fn memory(g: &Gfx) -> String {
    std::thread::sleep(Duration::from_millis(120));
    let (local, other) = g.test_gpu_bytes().unwrap();
    let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), &mut m as *mut _ as _, size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32).unwrap();
    }
    // 同时报告真实持有的纹理像素量；驱动缓存、行对齐和 DIB 不计入这两项。
    let (mut pad, mut back) = (0, 0);
    for c in &g.gpu.as_ref().unwrap().canvases {
        if c.pad.borrow().is_some() { pad += Room::area(c.room.get().at) * 4; }
        if c.back.borrow().is_some() { back += Room::area(c.back_room.get().at) * 4; }
    }
    format!("dxgi_KiB={} local_KiB={} nonlocal_KiB={} ws_KiB={} private_KiB={} pad_KiB={} back_KiB={}",
        (local + other) / 1024, local / 1024, other / 1024, m.WorkingSetSize / 1024, m.PrivateUsage / 1024, pad / 1024, back / 1024)
}

fn measure(g: &Gfx, scene: &str, phase: &str, surfaces: &[Surface]) -> u64 {
    let mut times = [0; 128];
    let now = Instant::now();
    render(g, surfaces, 0);
    let first = now.elapsed().as_micros();
    g.grew();
    for i in 1..=4 { render(g, surfaces, i); }
    for (i, t) in times.iter_mut().enumerate() {
        let now = Instant::now();
        render(g, surfaces, i);
        *t = now.elapsed().as_micros();
    }
    assert!(!g.grew(), "{scene} {phase} 稳态重绘扩容");
    times.sort_unstable();
    let pct = |p: usize| times[(p * times.len()).div_ceil(100) - 1];
    let pixels = digest(surfaces);
    println!("CANVAS {scene} {phase} {} first_us={first} p50_us={} p95_us={} p99_us={} pixels={pixels:016x}",
        memory(g), pct(50), pct(95), pct(99));
    // 只在额外的像素核对轮次导出测试图案。摘要变化时可定位到具体坐标和通道。
    if let Some(root) = std::env::var_os("DG_CANVAS_PIXELS") {
        for (i, s) in surfaces.iter().enumerate() {
            let name = format!("{scene}-{phase}-{i}-{}x{}.bgra", s.w, s.h);
            assert!(s.bits(|px, _| std::fs::write(std::path::Path::new(&root).join(name), px).unwrap()));
        }
    }
    pixels
}

/// cargo test --release gfx::idle_canvas::idle_canvas_profile -- --ignored --exact --nocapture --test-threads=1
#[test]
#[ignore = "需要硬件显卡和窗口站，只创建隐藏窗口；单进程依次测三个桌面场景"]
fn idle_canvas_profile() {
    let wide = [(3840, 96, 2.), (2600, 280, 2.)];
    let mixed = [wide[0], wide[1], (96, 3840, 2.), (280, 2600, 2.)];
    let desktop = [(1920, 48, 1.), (1380, 120, 1.)];
    for (name, sizes) in [("4k", &wide[..]), ("mixed", &mixed[..]), ("desktop", &desktop[..])] {
        let g = Gfx::new(RENDER_GPU).unwrap();
        assert_eq!(g.kind, RENDER_GPU);
        println!("CANVAS {name} device {}", memory(&g));
        let mut layers: Vec<_> = sizes.iter().copied().map(surface).collect();
        let strips = measure(&g, name, "strips", &layers);
        // 岛展开、控制面板和横向弹窗与常驻条形窗口交替完整重绘。
        layers.extend([(650, 460, 1.25), (920, 1120, 2.), (1040, 640, 2.)].map(surface));
        measure(&g, name, "panels", &layers);
        layers.truncate(sizes.len());
        // 用真实 slim 路径模拟经过两轮定时器，第一轮仍有面板历史，之后仅条形在画。
        g.slim();
        render(&g, &layers, 0);
        g.slim();
        g.relax();
        assert_eq!(measure(&g, name, "closed", &layers), strips);
        g.slim();
        g.slim();
        g.relax();
        let idle = digest(&layers);
        assert_eq!(idle, strips);
        println!("CANVAS {name} idle {} pixels={idle:016x}", memory(&g));
        assert_eq!(measure(&g, name, "resume", &layers), strips);
    }
}
