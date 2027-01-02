// 由 tools/capabilities.mjs 根据 sdk/capabilities.json 自动生成，请勿手改。
#[allow(dead_code)]
pub const FROZEN_API: u32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum CapStatus {
    Experimental,
    Stable,
    Deprecated,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct CapDef {
    pub name: &'static str,
    pub since: &'static str,
    pub legacy_api: u32,
    pub status: CapStatus,
    pub perms: &'static [&'static str],
}

pub const CAPS: &[CapDef] = &[
    CapDef { name: "js.runtime", since: "0.2.2", legacy_api: 4, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "theme.look", since: "0.2.2", legacy_api: 4, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "control.widget", since: "0.2.2", legacy_api: 4, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "replaces.module", since: "0.2.2", legacy_api: 4, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "search.provider", since: "0.2.2", legacy_api: 4, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "layer.host", since: "0.2.3", legacy_api: 5, status: CapStatus::Stable, perms: &["layer"] },
    CapDef { name: "layout.metrics", since: "0.2.3", legacy_api: 5, status: CapStatus::Stable, perms: &["layout"] },
    CapDef { name: "icons.pack", since: "0.2.4", legacy_api: 6, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "slot.tray-child", since: "0.2.4", legacy_api: 6, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "ipc.bridge", since: "0.2.5", legacy_api: 7, status: CapStatus::Stable, perms: &["ipc"] },
    CapDef { name: "dock.poke", since: "0.2.6", legacy_api: 8, status: CapStatus::Stable, perms: &["layer"] },
    CapDef { name: "layer.material", since: "0.2.7", legacy_api: 9, status: CapStatus::Stable, perms: &["layer"] },
    CapDef { name: "island.provider", since: "0.2.7", legacy_api: 10, status: CapStatus::Stable, perms: &["island"] },
    CapDef { name: "commands.register", since: "0.2.7", legacy_api: 10, status: CapStatus::Stable, perms: &[] },
    CapDef { name: "bus.service", since: "0.2.7", legacy_api: 10, status: CapStatus::Stable, perms: &["bus"] },
    CapDef { name: "sound.play", since: "0.2.8", legacy_api: 11, status: CapStatus::Stable, perms: &["sound"] },
    CapDef { name: "calendar.read", since: "0.2.8", legacy_api: 11, status: CapStatus::Stable, perms: &["calendar"] },
    CapDef { name: "spectrum.basic", since: "0.2.8", legacy_api: 11, status: CapStatus::Stable, perms: &["spectrum"] },
    CapDef { name: "layer.visibility", since: "0.3.0", legacy_api: 12, status: CapStatus::Stable, perms: &["layer"] },
    CapDef { name: "media.progress", since: "0.3.0", legacy_api: 12, status: CapStatus::Stable, perms: &["media"] },
    CapDef { name: "media.cover", since: "0.3.0", legacy_api: 12, status: CapStatus::Stable, perms: &["media", "layer"] },
    CapDef { name: "spectrum.detailed", since: "0.3.0", legacy_api: 12, status: CapStatus::Stable, perms: &["spectrum"] },
    CapDef { name: "spectrum.waveform", since: "0.3.0", legacy_api: 12, status: CapStatus::Stable, perms: &["spectrum", "waveform"] },
    CapDef { name: "canvas.commands", since: "0.3.0", legacy_api: 12, status: CapStatus::Stable, perms: &[] },
];

/// 解析清单中的 requires= / optional= 逗号分隔能力列表，保持原序并去重。
pub fn parse_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !out.iter().any(|x| x == item) {
            out.push(item.into());
        }
    }
    out
}

/// 稳定与弃用缓冲期内的能力视为受支持；实验能力默认关闭，未知能力返回 false。
pub fn supported(name: &str) -> bool {
    CAPS.iter().any(|c| c.name == name && matches!(c.status, CapStatus::Stable | CapStatus::Deprecated))
}

/// 返回 requires 中当前宿主不支持的能力名列表。
pub fn missing<'a>(requires: &'a [String]) -> Vec<&'a str> {
    requires.iter().map(String::as_str).filter(|name| !supported(name)).collect()
}

/// 返回当前宿主实际支持的全部能力名（用于注入 JS 运行时 desk.capabilities）。
pub fn supported_names() -> Vec<&'static str> {
    CAPS.iter().filter(|c| matches!(c.status, CapStatus::Stable | CapStatus::Deprecated)).map(|c| c.name).collect()
}
