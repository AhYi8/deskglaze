use super::*;
use std::time::Duration;

#[test]
fn render_config_is_minimal_and_scoped() {
    let layout = serde_json::to_string(&crate::layer::test_layout()).unwrap();
    let ch = Channel::new(
        "x",
        &layout,
        r#""dir":"fixture","level":8,"perms":["files","run","layer"],"sets":{"password":"omit"}"#,
    )
    .unwrap();
    let s = ch.feed.next().unwrap();
    assert!(!s.contains("password") && !s.contains("omit"));
    let init: Init = serde_json::from_str(&s).unwrap();
    assert!(init.layers && !init.files && init.wide && init.repeated_rows);
    let mut legacy: serde_json::Value = serde_json::from_str(&s).unwrap();
    legacy.as_object_mut().unwrap().remove("repeated_rows");
    assert!(!serde_json::from_value::<Init>(legacy).unwrap().repeated_rows);
    ch.feed.shut(true);
    assert!(!ch.wait_for_draw());
}

#[test]
fn interrupted_direct_pipe_ends_only_its_instance_after_the_handoff() {
    // A removal does not start a renderer. The handoff must still bind a worker
    // so an EOF can close the reply stream while the control stream stays open.
    for partial in [false, true] {
        let (control, mut parent) = pipe().unwrap();
        let (mut replies, output) = pipe().unwrap();
        let (direct, mut script) = pipe().unwrap();
        let server = std::thread::spawn(move || session(control, output, Some(direct)));
        let init = serde_json::json!({"id":"a","dir":"fixture","layers":true,
            "files":false,"wide":true,"layout":crate::layer::test_layout(),"repeated_rows":true});
        writeln!(parent, "{init}").unwrap();
        writeln!(parent, "{}", r#"{"t":"layer","id":"a","name":"gone","v":null}"#).unwrap();
        writeln!(parent, "{}", r#"{"t":"direct_go","id":"a"}"#).unwrap();
        if partial { script.write_all(br#"{"t":"layer","id":"a""#).unwrap(); }
        drop(script);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = replies.read(&mut [0; 1]);
            let _ = tx.send(matches!(result, Ok(0)) || result.is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe));
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).expect("reply pipe remained open"));
        drop(parent);
        server.join().unwrap().unwrap();
    }
}

#[test]
fn shared_frames_preserve_mixed_pixels_and_legacy_boundaries() {
    use crate::raster::Frame;
    // An odd stride in pixels, a partial final mask byte, transparency, and
    // differences confined to the last channel of the last pixel of each row.
    let frame = |ticket, row: fn(u32) -> u8| {
        let (w, h) = (101u32, 61u32);
        let mut pixels = vec![0; (w * h * 4) as usize];
        for (y, scan) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
            scan[8..12].copy_from_slice(&[2, 4, 8, 16]);
            *scan.last_mut().unwrap() = row(y as u32);
        }
        Frame { ticket, w, h, pixels }
    };
    let mut stream = vec![];
    let mut expected = vec![];
    for (f, negotiated, compact) in [
        (frame(1, |_| 0), false, false),
        (frame(2, |y| (y / 4) as u8), true, true),
        (frame(3, |y| y as u8), true, false),
        // Probes find repeats, but fewer than a quarter of the rows repeat.
        (frame(4, |y| y.saturating_sub(10) as u8), true, false),
        (frame(5, |y| if y < 16 { y as u8 } else { 255 }), true, true),
        (Frame { ticket: u64::MAX, w: 1, h: 4096, pixels: vec![7; 16384] }, true, true),
        // More than 64 KiB of literal rows exercises the in-place decode.
        (Frame { ticket: 7, w: 512, h: 100, pixels: (0..100).flat_map(|y| [y / 2; 2048]).collect() }, true, true),
        // Prefix ends once mid-run and once before an entirely repeated tail.
        (Frame { ticket: 8, w: 513, h: 131, pixels: (0..131).flat_map(|y| [y / 3; 2052]).collect() }, true, true),
        (Frame { ticket: 9, w: 513, h: 131, pixels: (0..131).flat_map(|y| [y.min(41); 2052]).collect() }, true, true),
        (Frame { ticket: 6, w: 1, h: 1, pixels: vec![0; 4] }, true, false),
    ] {
        let start = stream.len();
        let stride = f.w as usize * 4;
        let packet = Reply::capture(f.ticket, f.w, f.h, negotiated, None,
            |y| &f.pixels[y * stride..(y + 1) * stride]);
        write_frame(&mut stream, packet).unwrap();
        let packet = &stream[start..];
        if compact {
            assert!(packet.starts_with(b"DGROWS ") && packet.len() < f.pixels.len());
        } else {
            assert!(packet.starts_with(b"DGPIX ") && packet.ends_with(&f.pixels));
        }
        expected.push(f);
    }
    let mut input = stream.as_slice();
    for f in expected {
        let mut line = vec![];
        input.read_until(b'\n', &mut line).unwrap();
        assert!(read_reply(&line, &mut input).unwrap() == f, "ticket {}", f.ticket);
    }
    assert!(input.is_empty());
}

#[test]
fn shared_rows_reject_invalid_shapes_masks_and_truncation() {
    let payload = [2, 5, 4, 3, 2];
    for header in [
        "DGROWS 1 1 2", "DGROWS 1 1 2 1 extra", "DGROWS 1 0 2 1", "DGROWS 1 4097 2 1",
        "DGROWS 1 1 4097 1", "DGROWS 1 1025 1024 1", "DGROWS 1 1 2 0", "DGROWS 1 1 2 2",
        "DGROWS 1 1 2 18446744073709551615", "DGROWS 1 1 3 1", "DGROWS BAD 1 2 1",
    ] {
        assert!(read_reply(header.as_bytes(), &mut payload.as_slice()).is_none(), "{header}");
    }
    let line = b"DGROWS 1 1 2 1\n";
    for bit in [0, 1, 4, 0x82] {
        let bytes = [bit, 5, 4, 3, 2];
        assert!(read_reply(line, &mut bytes.as_slice()).is_none());
    }
    for n in 0..payload.len() {
        assert!(read_reply(line, &mut &payload[..n]).is_none());
    }
    assert_eq!(read_reply(line, &mut payload.as_slice()).unwrap().pixels, [5, 4, 3, 2].repeat(2));
}

#[test]
#[ignore = "set DESKGLAZE_TEST_HOST; run the renderer tests serially"]
fn blocked_reply_is_private() {
    let exe = std::env::var_os("DESKGLAZE_TEST_HOST").unwrap();
    let init = serde_json::json!({"id":"fixture","dir":std::env::temp_dir(),"layers":false,
        "files":false,"wide":true,"layout":crate::layer::test_layout()})
    .to_string();
    let send = |w: &mut File, n| {
        let cmd = crate::raster::Request {
            ticket: n,
            size: [512., 512.],
            scale: 1.,
            zoom: 1.,
            ink: 0,
            ops: crate::canvas::parse("rect 0 0 512 512 0 #ff0000"),
        };
        writeln!(
            w,
            "{{\"t\":\"paint\",\"data\":{}}}",
            serde_json::to_string(&cmd).unwrap()
        )
        .unwrap();
    };
    let (_sa, pid, mut wa, ra) = connect(&exe, None).unwrap();
    let (_sb, pid2, mut wb, rb) = connect(&exe, None).unwrap();
    assert_eq!(pid, pid2);
    writeln!(wa, "{init}").unwrap();
    writeln!(wb, "{init}").unwrap();
    let mut a = BufReader::new(ra);
    let mut b = BufReader::new(rb);
    let read = |r: &mut BufReader<File>| {
        let mut header = String::new();
        r.read_line(&mut header).unwrap();
        header
    };
    send(&mut wa, 1);
    let ta = read(&mut a);
    assert!(ta.starts_with("STA "));
    assert_eq!(read(&mut a), "DGPIX 1 512 512\n");
    // A's pipe is only 64 KiB. Leave its 1 MiB payload undrained until B has completed.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut tb = String::new();
        for ticket in 2..=5 {
            send(&mut wb, ticket);
            if ticket == 2 {
                tb = read(&mut b);
            }
            let header = read(&mut b);
            let f = read_frame(header.strip_prefix("DGPIX ").unwrap().as_bytes(), &mut b).unwrap();
            assert_eq!(ticket, f.ticket);
            assert_eq!(&f.pixels[4..8], &[0, 0, 255, 255]);
        }
        tx.send(tb).unwrap();
    });
    let tb = rx
        .recv_timeout(Duration::from_secs(8))
        .expect("B stalled behind A");
    assert!(tb.starts_with("STA ") && ta != tb);
    let f = read_frame(b"1 512 512", &mut a).unwrap();
    assert_eq!(&f.pixels[4..8], &[0, 0, 255, 255]);
}

#[test]
#[ignore = "set DESKGLAZE_TEST_HOST; run the renderer tests serially"]
fn renderer_failure_falls_back_without_restarting_script_only_peer() {
    let mut l = Link::default();
    l.layout(crate::layer::test_layout());
    let root = std::env::temp_dir().join(format!("dg-render-fault-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("test.js"),
        "let n=0; desk.on('act',()=>desk.sub(String(++n))); desk.sub('ready');",
    )
    .unwrap();
    let dir = quote(&root.to_string_lossy());
    let rest = format!(
        r#""dir":{dir},"file":"test.js","data":{dir},"perms":[],"sets":{{}},"level":11,"lang":"en","api":11"#
    );
    for id in ["a", "b"] {
        l.launch(false, 0, id, &rest, &[]).unwrap();
    }
    let wait = |l: &mut Link, id: &str, check: fn(&What) -> bool| {
        let timeout = Instant::now() + Duration::from_secs(10);
        while Instant::now() < timeout {
            for m in l.take() {
                if m.id == id && check(&m.what) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("no response from {id}");
    };
    let ping = |l: &mut Link| {
        l.event("b", "act", "{}");
        wait(
            l,
            "b",
            |m| matches!(m,What::Out(o) if o.sub.as_deref().is_some_and(|s|s.parse::<u32>().is_ok())),
        );
    };
    ping(&mut l);
    let peer = |l: &Link| {
        l.workers["b"]
            .tx
            .as_ref()
            .unwrap()
            .child
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .id()
    };
    let pid = peer(&l);
    let paint = |l: &mut Link| {
        let cmd = crate::raster::Request {
            ticket: 1,
            size: [16., 16.],
            scale: 1.,
            zoom: 1.,
            ink: 0,
            ops: crate::canvas::parse("rect 0 0 16 16 0 #ff0000"),
        };
        let msg = format!(
            "{{\"t\":\"paint\",\"id\":\"a\",\"data\":{}}}",
            serde_json::to_string(&cmd).unwrap()
        );
        assert_eq!(
            l.workers["a"].tx.as_ref().unwrap().paint_queue().send(&msg),
            Fed::New
        );
        wait(l, "a", |m| matches!(m,What::Pixels(f) if f.ticket==1));
    };
    paint(&mut l);
    assert_eq!(
        l.workers["b"]
            .tx
            .as_ref()
            .unwrap()
            .render
            .as_ref()
            .unwrap()
            .pid
            .load(Ordering::Acquire),
        0
    );
    // Only terminate the renderer launched by this test's private child pool.
    SERVER
        .lock()
        .unwrap()
        .upgrade()
        .unwrap()
        .0
        .lock()
        .unwrap()
        .kill()
        .unwrap();
    wait(&mut l, "a", |m| matches!(m, What::Dead));
    assert!(l.workers["a"].private_render);
    l.launch(false, 0, "a", &rest, &[]).unwrap();
    paint(&mut l);
    ping(&mut l);
    assert_eq!(peer(&l), pid);
    l.keep(&[]);
    std::fs::remove_file(root.join("test.js")).unwrap();
    let _ = std::fs::remove_dir(root);
}
