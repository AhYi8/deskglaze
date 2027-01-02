//! A single native renderer per app. Its control pipe carries only endpoint pairs.
//! Each worker has its own two pipes, bounded input queue and STA, including pixel
//! replies. Neither scripts nor the main UI share an I/O wait with another client.
use super::*;
use crate::layer::{Output, Renderer};
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Weak;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};

static SERVING: AtomicBool = AtomicBool::new(false);
pub(crate) fn serving() -> bool {
    SERVING.load(Ordering::Relaxed)
}

struct Server(Mutex<Child>);
static SERVER: Mutex<Weak<Server>> = Mutex::new(Weak::new());

#[cfg(test)]
#[path = "render_pipe_tests.rs"]
mod tests;

mod bands;
mod replay;
pub(crate) use replay::PanelReplay;

fn pipe() -> io::Result<(File, File)> {
    let (mut r, mut w) = (HANDLE::default(), HANDLE::default());
    unsafe {
        windows::Win32::System::Pipes::CreatePipe(&mut r, &mut w, None, 65536)?;
        Ok((File::from_raw_handle(r.0), File::from_raw_handle(w.0)))
    }
}

// Only the drawing child gets the two handles. In particular there are no
// inheritable handles that concurrently starting JS processes could keep open.
fn endpoint_raw(target_proc: HANDLE, file: &File) -> io::Result<usize> {
    let mut copy = HANDLE::default();
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            HANDLE(file.as_raw_handle()),
            target_proc,
            &mut copy,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )?;
    }
    Ok(copy.0 as usize)
}

fn endpoint(child: &Child, file: &File) -> io::Result<usize> {
    endpoint_raw(HANDLE(child.as_raw_handle()), file)
}

fn duplicate_to_child(child: &Arc<Mutex<Option<Child>>>, file: &File) -> Option<usize> {
    let guard = child.lock().ok()?;
    let c = guard.as_ref()?;
    endpoint(c, file).ok()
}

/// 管道比进程先断，给它一点时间退完
fn host_gone(child: &Mutex<Option<Child>>) -> bool {
    for _ in 0..10 {
        match child.lock().unwrap().as_mut().map(Child::try_wait) {
            None | Some(Ok(Some(_))) => return true,
            Some(Err(_)) => return false,
            Some(Ok(None)) => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}
fn connect(exe: &std::ffi::OsStr, direct_in: Option<&File>) -> io::Result<(Arc<Server>, u32, File, File)> {
    let (input, requests) = pipe()?;
    let (replies, output) = pipe()?;
    let mut slot = SERVER.lock().unwrap();
    let server = match slot.upgrade() {
        Some(s) if s.0.lock().unwrap().try_wait()?.is_none() => s,
        _ => {
            let c = Command::new(exe)
                .arg("--plugin-render")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_4000)
                .spawn()?;
            let s = Arc::new(Server(Mutex::new(c)));
            *slot = Arc::downgrade(&s);
            s
        }
    };
    let mut c = server.0.lock().unwrap();
    let pair = [endpoint(&c, &input)?, endpoint(&c, &output)?];
    let direct_h = direct_in.map(|f| endpoint(&c, f)).transpose()?;
    let pid = c.id();
    if let Some(d) = direct_h {
        writeln!(c.stdin.as_mut().unwrap(), "{} {} {d}", pair[0], pair[1])?;
    } else {
        writeln!(c.stdin.as_mut().unwrap(), "{} {}", pair[0], pair[1])?;
    }
    drop(c);
    Ok((server, pid, requests, replies))
}

pub(super) struct Channel {
    pub feed: Arc<Feed>,
    pub(super) pid: AtomicU32,
    tid: AtomicU32,
    layers: bool,
    failed: AtomicBool,
}

impl Channel {
    pub fn new(id: &str, layout: &str, rest: &str) -> serde_json::Result<Arc<Self>> {
        // The renderer never needs user settings, JS source or non-rendering permissions.
        #[derive(serde::Deserialize)]
        struct Options {
            dir: String,
            #[serde(default)]
            level: u32,
            #[serde(default)]
            perms: Vec<String>,
            #[serde(default)]
            req: Vec<String>,
            #[serde(default)]
            opt: Vec<String>,
        }
        let info: Options = serde_json::from_str(&format!("{{{rest}}}"))?;
        let needs_platform = crate::plugin::Plugin::needs_platform_for(info.level, &info.req, &info.opt);
        let layers = info.perms.iter().any(|p| p == "layer");
        let files = needs_platform && info.perms.iter().any(|p| p == "files");
        let wide = info.level >= 8 || crate::plugin::Plugin::has_declared(&info.req, &info.opt, "dock.poke");
        let feed = Arc::new(Feed::new(256, 4 << 20));
        feed.send(&format!(r#"{{"id":{},"dir":{},"layout":{layout},"layers":{layers},"files":{files},"wide":{wide},"repeated_rows":true}}"#,quote(id),quote(&info.dir)));
        Ok(Arc::new(Self {
            feed,
            pid: 0.into(),
            tid: 0.into(),
            layers,
            failed: false.into(),
        }))
    }
    // Keep the coalesced layout / peer snapshots for the first frame. A tray
    // script that never draws does not need pipes, a window thread or a GPU.
    fn wait_for_draw(&self) -> bool {
        let mut q = self.feed.q.lock().unwrap();
        while !q.shut {
            if q.v.iter().any(|m| {
                m.text.starts_with(r#"{"t":"layer","#) || m.text.starts_with(r#"{"t":"paint","#)
            }) || q.v.len() >= self.feed.lines / 2
                || q.bytes >= self.feed.bytes / 2
            {
                return true;
            }
            q = self.feed.bell.wait(q).unwrap();
        }
        false
    }
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        self.feed.shut(true);
    }
    pub fn owns(&self, hwnd: isize) -> bool {
        let mut pid = 0;
        let tid = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                HWND(hwnd as _),
                Some(&mut pid),
            )
        };
        tid != 0
            && tid == self.tid.load(Ordering::Acquire)
            && pid == self.pid.load(Ordering::Acquire)
    }
    pub fn start(
        self: &Arc<Self>,
        exe: std::ffi::OsString,
        id: String,
        script: Arc<Feed>,
        child: Arc<Mutex<Option<Child>>>,
        tell: impl Fn(Msg) + Send + 'static,
    ) -> io::Result<()> {
        let channel = self.clone();
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                if !channel.wait_for_draw() {
                    return;
                }
                if let Err(e) = channel.run(&exe, &id, script, &child, tell) {
                    crate::config::log(&format!("插件 {id} 绘制管道异常: {e}"));
                }
                // Normal unload closes the request queue first. A broken renderer
                // otherwise follows the existing per-instance restart path.
                // 脚本宿主自己退出时直连管道也会断，不算绘制故障，重启后仍用共享绘制。
                if !channel.feed.q.lock().unwrap().shut && !host_gone(&child) {
                    channel.fail();
                    if let Some(c) = child.lock().unwrap().as_mut() {
                        let _ = c.kill();
                    }
                }
            })?;
        Ok(())
    }
    fn run(
        &self,
        exe: &std::ffi::OsStr,
        id: &str,
        script: Arc<Feed>,
        child: &Arc<Mutex<Option<Child>>>,
        tell: impl Fn(Msg),
    ) -> io::Result<()> {
        let direct_pair = if self.layers { Some(pipe()?) } else { None };
        let (direct_r, direct_w) = match direct_pair {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };
        let (_server, pid, mut w, r) = connect(exe, direct_r.as_ref())?;
        drop(direct_r);
        self.pid.store(pid, Ordering::Release);
        let queue = self.feed.clone();
        let host_for_direct = child.clone();
        let id_for_direct = id.to_owned();
        let mut pending_direct = direct_w.map(|dw| (dw, script.clone()));
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut buf = Vec::new();
                while let Some(s) = queue.pull() {
                    let is_layer = s.starts_with(r#"{"t":"layer","#);
                    buf.clear();
                    buf.reserve(s.len() + 1);
                    buf.extend_from_slice(s.as_bytes());
                    buf.push(b'\n');
                    if w.write_all(&buf).is_err() {
                        break;
                    }
                    // 首帧图层写入主管道后再把直连写端交给脚本宿主；若入队失败则关闭目标进程中的重复句柄防泄漏。
                    if is_layer {
                        if let Some((dw, host_feed)) = pending_direct.take() {
                            if let Some(h) = duplicate_to_child(&host_for_direct, &dw) {
                                let msg = format!(r#"{{"t":"direct","id":{},"pipe":{h}}}"#, quote(&id_for_direct));
                                if matches!(host_feed.send(&msg), Fed::Full | Fed::Shut) {
                                    if let Some(c) = host_for_direct.lock().unwrap().as_ref() {
                                        unsafe {
                                            let _ = DuplicateHandle(
                                                HANDLE(c.as_raw_handle()),
                                                HANDLE(h as _),
                                                HANDLE::default(),
                                                std::ptr::null_mut(),
                                                0,
                                                false,
                                                DUPLICATE_CLOSE_SOURCE,
                                            );
                                        }
                                    }
                                }
                            }
                            drop(dw);
                        }
                    }
                }
            })?;
        let mut r = BufReader::new(r);
        let mut line = Vec::new();
        loop {
            line.clear();
            if !matches!((&mut r).take(LINE).read_until(b'\n', &mut line),Ok(n) if n>0 && line.ends_with(b"\n"))
            {
                break;
            }
            if line.starts_with(b"DGPIX ") || line.starts_with(b"DGROWS ") {
                let Some(frame) = read_reply(&line, &mut r) else {
                    break;
                };
                tell(Msg {
                    id: id.into(),
                    what: What::Pixels(frame),
                });
                continue;
            }
            let Ok(s) = std::str::from_utf8(&line) else {
                break;
            };
            if let Some(tid) = s.strip_prefix("STA ") {
                let Ok(tid) = tid.trim().parse() else { break };
                self.tid.store(tid, Ordering::Release);
            } else if let Some(data) = s.strip_prefix("INPUT ") {
                let msg = format!(
                    r#"{{"t":"event","id":{},"name":"layer","data":{}}}"#,
                    quote(id),
                    data.trim_end()
                );
                if script.send_owned(msg) == Fed::Full {
                    break;
                }
            } else if let Some(m) =
                parse(s).filter(|m| m.id == id && matches!(m.what, What::Desktop(_)))
            {
                tell(m);
            }
        }
        Ok(())
    }
}

// DGROWS ticket width height literal_rows\n, followed by one bit per scanline
// (low bit first, 1 repeats the previous row) and the remaining BGRA rows.
const ROW_MASK: usize = 4096 / 8;

fn repeated(mask: &[u8], y: usize) -> bool {
    mask[y / 8] & (1 << (y % 8)) != 0
}

// A packet owns all its data before the GPU is unmapped. Only complete images
// become raster::Frame, and a blocked pipe never holds the shared device lock.
pub(crate) struct Reply {
    ticket: u64,
    w: u32,
    h: u32,
    mask: Vec<u8>,
    pixels: Vec<u8>,
}

impl From<crate::raster::Frame> for Reply {
    fn from(f: crate::raster::Frame) -> Self {
        Self { ticket: f.ticket, w: f.w, h: f.h, mask: Vec::new(), pixels: f.pixels }
    }
}

impl Reply {
    #[cfg(test)]
    pub(crate) fn raw_pixels(self) -> Vec<u8> {
        assert!(self.mask.is_empty());
        self.pixels
    }

    pub(crate) fn capture<'a>(
        ticket: u64, w: u32, h: u32, rows: bool,
        block: Option<&[u8]>, row: impl Fn(usize) -> &'a [u8],
    ) -> Self {
        // The GPU readback is already validated and rows exclude driver padding.
        let (stride, height) = (w as usize * 4, h as usize);
        let len = stride * height;
        debug_assert_eq!(crate::raster::bytes(w, h), Some(len));
        let same = |y: usize| row(y - 1) == row(y);
        // Probe only a few rows for photos or gradients. Bound the time under
        // the device lock by abandoning the scan once the saving is too small.
        if rows && height >= 8 && len >= 16 << 10
            && (height <= 16 || (0..16).filter(|&i| same(1 + i * (height - 1) / 16)).take(2).count() == 2)
        {
            let mut bits = [0u8; ROW_MASK];
            let mask = &mut bits[..height.div_ceil(8)];
            let limit = (len * 3 / 4 - mask.len()) / stride;
            let mut literals = 1;
            for y in 1..height {
                if same(y) { mask[y / 8] |= 1 << (y % 8); }
                else {
                    literals += 1;
                    if literals > limit { break; }
                }
            }
            if literals <= limit {
                let mut pixels = Vec::with_capacity(literals * stride);
                for y in 0..height {
                    if !repeated(mask, y) { pixels.extend_from_slice(row(y)); }
                }
                return Self { ticket, w, h, mask: mask.to_vec(), pixels };
            }
        }
        let pixels = if let Some(data) = block {
            data.to_vec()
        } else {
            let mut pixels = Vec::with_capacity(len);
            for y in 0..height { pixels.extend_from_slice(row(y)); }
            pixels
        };
        Self { ticket, w, h, mask: Vec::new(), pixels }
    }
}

pub(crate) fn write_frame(w: &mut impl Write, f: impl Into<Reply>) -> io::Result<()> {
    let f = f.into();
    let mut header = io::Cursor::new([0u8; 64 + ROW_MASK]);
    if f.mask.is_empty() {
        writeln!(header, "DGPIX {} {} {}", f.ticket, f.w, f.h)?;
    } else {
        let literals = f.pixels.len() / (f.w as usize * 4);
        writeln!(header, "DGROWS {} {} {} {}", f.ticket, f.w, f.h, literals)?;
        header.write_all(&f.mask)?;
    }
    w.write_all(&header.get_ref()[..header.position() as usize])?;
    w.write_all(&f.pixels)?;
    w.flush()
}

fn read_reply(line: &[u8], r: &mut impl Read) -> Option<crate::raster::Frame> {
    if let Some(header) = line.strip_prefix(b"DGPIX ") { return read_frame(header, r); }
    let mut it = std::str::from_utf8(line.strip_prefix(b"DGROWS ")?).ok()?.split_ascii_whitespace();
    let ticket = it.next()?.parse().ok()?;
    let w = it.next()?.parse().ok()?;
    let h = it.next()?.parse().ok()?;
    let mut literals: usize = it.next()?.parse().ok()?;
    let len = crate::raster::bytes(w, h)?;
    let (stride, height) = (w as usize * 4, h as usize);
    if it.next().is_some() || literals == 0 || literals >= height { return None; }
    let mut bits = [0u8; ROW_MASK];
    let mask = bits.get_mut(..height.div_ceil(8))?;
    r.read_exact(mask).ok()?;
    if repeated(mask, 0) || (height..mask.len() * 8).any(|y| repeated(mask, y))
        || mask.iter().map(|b| b.count_ones() as usize).sum::<usize>() != height - literals {
        return None;
    }
    // Small packets can expand forwards without zeroing and then overwriting
    // every page of the destination. Validate the entire mask before allocating.
    if literals * stride <= 64 << 10 {
        let mut rows = vec![0; literals * stride];
        r.read_exact(&mut rows).ok()?;
        let mut pixels = Vec::with_capacity(len);
        let mut end = 0;
        for y in 0..height {
            if !repeated(mask, y) { end += stride; }
            pixels.extend_from_slice(&rows[end - stride..end]);
        }
        return Some(crate::raster::Frame { ticket, w, h, pixels });
    }
    // Read all literals in one transfer. Append the tail from that intact
    // prefix, so repeated rows never need a preliminary zero fill or another
    // allocation. Only the overlapping prefix must then expand backwards.
    let prefix = literals;
    let mut pixels = Vec::with_capacity(len);
    pixels.resize(prefix * stride, 0);
    r.read_exact(&mut pixels).ok()?;
    literals -= (0..prefix).filter(|&y| repeated(mask, y)).count();
    let mut end = literals * stride;
    for y in prefix..height {
        if !repeated(mask, y) { end += stride; }
        pixels.extend_from_within(end - stride..end);
    }
    debug_assert_eq!(end, prefix * stride);
    for y in (1..prefix).rev() {
        let src = (literals - 1) * stride;
        if src == y * stride { break; }
        pixels.copy_within(src..src + stride, y * stride);
        if !repeated(mask, y) { literals -= 1; }
    }
    Some(crate::raster::Frame { ticket, w, h, pixels })
}

pub(crate) fn serve() {
    SERVING.store(true, Ordering::Relaxed);
    if let Err(e) = crate::gfx::share_plugin_devices() {
        crate::config::log(&format!("共享绘制设备初始化失败: {e}"));
        return;
    }
    crate::lang::set(crate::config::Config::pick_lang());
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let mut parts = line.split_whitespace();
        let (Some(rs), Some(ws)) = (parts.next(), parts.next()) else { break };
        let (Ok(r), Ok(w)) = (rs.parse::<usize>(), ws.parse::<usize>()) else { break };
        let direct_r = parts.next().and_then(|s| s.parse::<usize>().ok()).filter(|&h| h != 0 && h != usize::MAX && h != r && h != w);
        if r == 0 || w == 0 || r == w {
            break;
        }
        // The only writer is the parent, which transferred each endpoint once.
        let (r, w) = unsafe { (File::from_raw_handle(r as _), File::from_raw_handle(w as _)) };
        let direct_r = direct_r.map(|h| unsafe { File::from_raw_handle(h as _) });
        let _ = std::thread::Builder::new().spawn(move || {
            use windows::Win32::System::WinRT::*;
            unsafe {
                if RoInitialize(RO_INIT_MULTITHREADED).is_err() {
                    return;
                }
            }
            let _ = session(r, w, direct_r);
            unsafe {
                RoUninitialize();
            }
        });
    }
}

#[derive(serde::Deserialize)]
struct Init {
    id: String,
    dir: std::path::PathBuf,
    layout: crate::layer::Layout,
    wide: bool,
    layers: bool,
    files: bool,
    #[serde(default)]
    repeated_rows: bool,
}

fn session(r: File, output: File, mut direct_r: Option<File>) -> io::Result<()> {
    let mut r = BufReader::with_capacity(64 * 1024, r);
    let mut line = String::new();
    (&mut r).take(LINE).read_line(&mut line)?;
    let Init {
        id,
        dir,
        layout,
        wide,
        layers,
        files,
        repeated_rows,
    } = serde_json::from_str(&line)?;
    let key = quote(&id);
    let sent = std::cell::Cell::new(false);
    let Some(mut renderer) = Renderer::new(id.clone(), dir, wide, files, layout, repeated_rows, move |msg| {
        let mut stream = &output;
        if !sent.replace(true) {
            let _ = writeln!(stream, "STA {}", unsafe { GetCurrentThreadId() });
        }
        let _ = match msg {
            Output::Pixels(px) => write_frame(&mut stream, px),
            Output::Input(data) => writeln!(stream, "INPUT {data}"),
            Output::Notice(n) => {
                if let Ok(data) = serde_json::to_string(&n) {
                    let _ = writeln!(stream, r#"{{"t":"desktop","id":{key},"data":{data}}}"#);
                }
                Ok(())
            }
        };
    }) else {
        return Ok(());
    };
    loop {
        line.clear();
        if (&mut r).take(4 << 20).read_line(&mut line)? == 0 || !line.ends_with('\n') {
            break;
        }
        if line.starts_with(r#"{"t":"layer","#) {
            if layers {
                if let Some(p) = parse_layer_for(&line, &id) {
                    renderer.submit(p);
                }
            }
        } else if line.starts_with(r#"{"t":"direct_go","#) {
            // 收到严格排在切换前所有主管道 layer 帧之后的 direct_go 屏障，再拉起宿主直连读取线程；该管道仅接受本插件的 layer 指令。
            if layers {
                #[derive(serde::Deserialize)]
                struct Go { id: String }
                if serde_json::from_str::<Go>(&line).is_ok_and(|g| g.id == id) {
                    if let Some(dr) = direct_r.take() {
                        let sub = renderer.direct();
                        let expected = id.clone();
                        // 已经交接后不能丢弃故障前的增量再继续收新补丁。启动失败时
                        // 退出当前 session，读取中断则由 DirectSubmitter 通知本实例退出。
                        std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
                            use windows::Win32::System::WinRT::*;
                            // 非标准字段的旧版解析回退仍使用 Windows.Data.Json。
                            if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() { return; }
                            let mut dr = BufReader::with_capacity(64 * 1024, dr);
                            let mut dline = String::new();
                            loop {
                                dline.clear();
                                match (&mut dr).take(4 << 20).read_line(&mut dline) {
                                    Ok(n) if n > 0 && dline.ends_with('\n') => {}
                                    _ => break,
                                }
                                if let Some(p) = parse_layer_for(&dline, &expected) {
                                    if !sub.submit(p) { break; }
                                }
                            }
                            unsafe { RoUninitialize(); }
                        })?;
                    }
                }
            }
        } else if line.starts_with(r#"{"t":"paint","#) {
            #[derive(serde::Deserialize)]
            struct Paint {
                data: crate::raster::Request,
            }
            if let Ok(p) = serde_json::from_str::<Paint>(&line) {
                renderer.paint(p.data);
            }
        } else {
            #[derive(serde::Deserialize)]
            struct Command {
                id: String,
                name: String,
                data: serde_json::Value,
            }
            let Ok(m) = serde_json::from_str::<Command>(&line) else {
                continue;
            };
            if m.name == "@layers" {
                if let Ok(list) = serde_json::from_value::<Vec<PeerLayer>>(m.data) {
                    renderer.peer(&m.id, &list);
                }
            } else if m.id == id {
                let data = match m.data {
                    serde_json::Value::String(s) => s,
                    v => v.to_string(),
                };
                renderer.command(&m.name, &data);
            }
        }
    }
    Ok(())
}
