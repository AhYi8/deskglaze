//! API 11. One state per loaded instance. Worker replies carry its generation.
use super::*;
use serde_json::{json, Value as V};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

#[derive(Default, Clone)]
pub(super) struct Traffic(Arc<AtomicU64>);
impl Traffic {
    pub fn add(&self, n: usize) {
        self.0.fetch_add(n as u64, Relaxed);
    }
}
#[derive(Default)]
pub(super) struct Metrics {
    pub cpu: u64,
    pub net: Traffic,
    last: Option<(Instant, u64)>,
}
impl Metrics {
    pub fn sampling(&self) -> bool {
        self.last.is_some_and(|(t, _)| t.elapsed() < Duration::from_secs(3))
    }
}
pub(super) fn cpu_time() -> u64 {
    let [mut a, mut b, mut k, mut u] = [FILETIME::default(); 4];
    let n = |v: FILETIME| (v.dwHighDateTime as u64) << 32 | v.dwLowDateTime as u64;
    unsafe {
        let _ = GetThreadTimes(GetCurrentThread(), &mut a, &mut b, &mut k, &mut u);
    }
    n(k) + n(u)
}
pub(super) fn stats(s: &mut Shared, heap: u64) -> String {
    let m = &mut s.metrics;
    let cpu = m.last.replace((Instant::now(), m.cpu)).and_then(|(t, c)| {
        let dt = t.elapsed().as_secs_f64();
        (0.1..=3.)
            .contains(&dt)
            .then(|| ((m.cpu - c) as f64 / 100000. / dt).min(100.))
    });
    let (streams, sounds) = s
        .platform
        .as_ref()
        .map_or((0, 0), |p| (p.streams.len(), p.sound.count()));
    serde_json::to_string(&crate::plugin::Usage {
        heap: heap as f64 / 1048576.,
        cpu,
        network: m.net.0.load(Relaxed),
        timers: s.timers.len(),
        tasks: s.busy,
        queued: s.jobs.len(),
        slow: s.slow,
        streams,
        sounds,
        micros: s.elapsed,
    })
    .unwrap_or_default()
}
#[derive(Clone)]
pub(super) struct Route(String, u32, Door);
impl Route {
    pub fn post(&self, u: Update) -> bool {
        self.2.send(Msg::Platform(self.0.clone(), self.1, u)).is_ok()
    }
}
pub(super) enum Update {
    Reply(u32, Result<u32, String>),
    Stream(u32, &'static str, String, Option<streams::Credit>),
}
pub(super) fn update(p: &mut Plug, u: Update) {
    match u {
        Update::Reply(call, r) => {
            let ok = r.is_ok();
            let text = r.map(|id| id.to_string()).unwrap_or_else(|e| e);
            p.turn(|c, p| p.done.clone().restore(c)?.call((call, ok, 0, text)));
        }
        Update::Stream(id, kind, data, _permit) => {
            if kind == "close" {
                if let Some(api) = p.s.borrow_mut().platform.as_mut() {
                    api.streams.remove(&id);
                }
            }
            p.event("@stream", &json!({"id":id,"kind":kind,"data":data}).to_string());
        }
    }
}
pub(super) struct State {
    route: Route,
    pub sound: playback::Sound,
    streams: HashMap<u32, streams::Connection>,
    files: Vec<(u32, PathBuf)>,
    next: u32,
}
impl State {
    pub(super) fn has_activity(&self) -> bool {
        !self.streams.is_empty() || self.sound.count() != 0
    }
    pub fn new(id: &str, gen: u32, door: Door, quiet: bool) -> Self {
        Self {
            route: Route(id.into(), gen, door),
            sound: playback::Sound::new(quiet),
            streams: HashMap::new(),
            files: vec![],
            next: 0,
        }
    }
}
// Drop paths are delivered by the UI, never taken from a script. A new drop revokes the previous set.
pub(super) fn dropped(s: &mut Shared, data: &str) -> Option<String> {
    if !s.may("files") {
        return None;
    }
    let a = s.platform.as_mut()?;
    let mut v: V = serde_json::from_str(data).ok()?;
    a.files.clear();
    let mut files = vec![];
    for path in v["files"].as_array()?.iter().take(16).filter_map(V::as_str) {
        let path = PathBuf::from(path);
        let Some(name) = path.file_name() else { continue };
        a.next = a.next.wrapping_add(1);
        files.push(json!({"id":a.next,"name":name.to_string_lossy()}));
        a.files.push((a.next, path));
    }
    v["files"] = V::Array(files);
    Some(v.to_string())
}
pub(super) enum Resource {
    Read(String),
    Write(String, Vec<u8>),
    Dropped(PathBuf),
    Image(String, u32, u32),
    Mixer(String),
    Brightness(Option<f32>),
}
pub(super) fn local(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    use std::{io::Read, os::windows::fs::MetadataExt};
    let m = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if m.file_attributes() & 0x400 != 0 || !m.is_file() || m.len() > max as u64 {
        return Err("invalid file or size".into());
    }
    let mut buf = Vec::with_capacity(m.len() as usize);
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(max as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max {
        return Err("size".into());
    }
    Ok(buf)
}
impl Resource {
    pub fn run(&self, dir: &Path, data: &Path) -> Answer {
        use windows::Win32::System::Com::*;
        let raw = |b: Vec<u8>| Ok((0, b64_encode(&b)));
        match self {
            Self::Read(name) => return raw(plugin_bytes(data, name, None)?),
            Self::Write(name, b) => return raw(plugin_bytes(data, name, Some(b))?),
            Self::Dropped(path) => return raw(local(path, FILE)?),
            Self::Brightness(v) => {
                if let Some(v) = v {
                    crate::sys::set_brightness(*v);
                }
                return Ok((0, json!(v.or_else(crate::sys::brightness)).to_string()));
            }
            _ => {}
        }
        let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let result = (|| match self {
            Self::Image(name, w, h) => {
                let b = local(&dir.join(name), 4 << 20)?;
                let (w, h, px) = crate::tasks::resize_image(&b, *w, *h).ok_or("image decode failed")?;
                Ok((0, json!({"width":w,"height":h,"bgra":b64_encode(&px)}).to_string()))
            }
            Self::Mixer(arg) => crate::mixer::plugin(arg).map(|v| (0, v.to_string())),
            _ => unreachable!(),
        })();
        if init {
            unsafe { CoUninitialize() }
        }
        result
    }
}
pub(super) fn bind<'js>(c: &Ctx<'js>, s: &Share, o: &Object<'js>) -> rquickjs::Result<()> {
    use rquickjs::{function::Opt, ArrayBuffer};
    let err = |c: &Ctx, msg: String| Exception::throw_message(c, &msg);
    o.set(
        "bytes",
        Function::new(c.clone(), move |c: Ctx<'js>, text: String, b64: bool| {
            let bytes = if b64 {
                b64_decode(&text, FILE).map_err(|e| err(&c, e))?
            } else {
                text.into_bytes()
            };
            ArrayBuffer::new(c, bytes)
        })?,
    )?;
    let q = s.clone();
    o.set(
        "resource",
        Function::new(
            c.clone(),
            move |c: Ctx<'js>,
                  call: u32,
                  method: String,
                  arg: String,
                  x: u32,
                  y: u32,
                  buf: Opt<ArrayBuffer<'js>>|
                  -> rquickjs::Result<()> {
                let grant = if method == "dropped" {
                    q.borrow()
                        .platform
                        .as_ref()
                        .and_then(|a| a.files.iter().find(|(id, _)| *id == x))
                        .map(|p| p.1.clone())
                } else {
                    None
                };
                let perm = match method.as_str() {
                    "image" => "",
                    "brightness" => "devices",
                    "mixer" => "audio",
                    _ => "files",
                };
                add(&q, perm, call, || {
                    if arg.len() > 1024 {
                        return Err("size".into());
                    }
                    let file = arg.len() <= 120 && plain(&arg);
                    Ok(Work::Resource(match method.as_str() {
                        "read" if file => Resource::Read(arg),
                        "write" if file => {
                            // SAFETY: copy while the JS context is suspended, before any further JS calls.
                            let b = buf
                                .0
                                .as_ref()
                                .and_then(|b| unsafe { b.as_bytes() })
                                .filter(|b| b.len() <= FILE)
                                .ok_or("invalid data")?;
                            Resource::Write(arg, b.to_vec())
                        }
                        "dropped" => Resource::Dropped(grant.ok_or("expired file grant")?),
                        "image" if file && crate::tasks::is_image(&arg) && x <= 512 && y <= 512 => {
                            Resource::Image(arg, x, y)
                        }
                        "mixer" => Resource::Mixer(arg),
                        "brightness" => Resource::Brightness(if arg.is_empty() {
                            None
                        } else {
                            Some(
                                arg.parse::<f32>()
                                    .ok()
                                    .filter(|v| (0.0..=1.0).contains(v))
                                    .ok_or("invalid level")?,
                            )
                        }),
                        _ => return Err("invalid name or arguments".into()),
                    }))
                })
                .map_err(|e| err(&c, e))
            },
        )?,
    )?;
    let q = s.clone();
    o.set(
        "sound",
        Function::new(
            c.clone(),
            move |c: Ctx<'js>, call: u32, arg: String| -> rquickjs::Result<()> {
                let mut s = q.borrow_mut();
                if !s.may("sound") {
                    return Err(err(&c, "permissions=sound".into()));
                }
                let dir = s.dir.clone();
                let a = s.platform.as_mut().unwrap();
                a.sound.send(&a.route, dir, call, &arg).map_err(|e| err(&c, e))
            },
        )?,
    )?;
    let q = s.clone();
    o.set(
        "stream",
        Function::new(
            c.clone(),
            move |c: Ctx<'js>, op: String, id: u32, data: String| -> rquickjs::Result<()> {
                let mut s = q.borrow_mut();
                if !s.may("net") {
                    return Err(err(&c, "permissions=net".into()));
                }
                let counter = s.metrics.net.clone();
                let a = s.platform.as_mut().unwrap();
                match op.as_str() {
                    "close" => {
                        if let Some(v) = a.streams.get(&id) {
                            v.stop();
                        }
                    }
                    "send" => a
                        .streams
                        .get(&id)
                        .ok_or_else(|| err(&c, "closed".into()))?
                        .send(data)
                        .map_err(|e| err(&c, e))?,
                    "ws" | "sse" if a.streams.len() < 2 && !a.streams.contains_key(&id) => {
                        let v =
                            streams::open(id, &data, op == "ws", a.route.clone(), counter).map_err(|e| err(&c, e))?;
                        a.streams.insert(id, v);
                    }
                    _ => return Err(err(&c, "stream limit".into())),
                }
                Ok(())
            },
        )?,
    )?;
    Ok(())
}
