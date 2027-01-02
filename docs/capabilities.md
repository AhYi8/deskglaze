<!-- 由 tools/capabilities.mjs 根据 sdk/capabilities.json 自动生成，请勿手改。 -->
# DeskGlaze 插件能力注册表

`api=12` 已作为存量整数门槛**冻结**。后续新增能力不再上涨 `api` 整数；仅当发生破坏兼容的变更（移除接口或改变既有语义）时才会上涨，且必须提前至少 **2 个小版本** 标记为 `deprecated`，弃用期内旧接口与 `requires=` 保持可用。

## 使用方式

在 `plugin.ini` 中声明必需与可选能力：

```ini
api=12
requires=js.runtime
optional=spectrum.detailed,x-preview.demo
permissions=spectrum
```

在 JS 插件中用 `desk.capabilities.has(name)` 做特性检测（与 `desk.permissions.includes(perm)` 正交，前者检测宿主能力，后者检测用户授权）。注意：`has()` 仅反映宿主是否支持该能力；若插件清单的 `api < 12`，调用受 `platform.js` 门控的能力（`spectrum.detailed`、`spectrum.waveform`、`media.progress`、`layer.visibility`）前还必须在 `requires=` 或 `optional=` 中显式声明。完整示例见 [examples/plugins/cap-demo](../examples/plugins/cap-demo)。

准入门槛、命名生命周期、防能力暴增原则与存量插件策略见 [具名能力管理规范](./capability-governance.md)。

- **实验能力**（`x-` 前缀）：不承诺兼容，默认不计入宿主稳定支持集合，推荐写在 `optional=` 中。
- **弃用能力**（`deprecated`）：缓冲期内宿主仍视为支持，校验器仅提示警告。
- **旧客户端兼容**：商店构建 `index-v2.json` 时会根据 `requires=` 中各能力的最大 `since` 自动推导 `minApp`，避免旧客户端装到无法运行的新版本。

## 具名能力（Capabilities）

| 能力名 | 引入版本 | 对应旧 api | 状态 | 所需权限 | 说明 | 降级建议 |
| --- | --- | --- | --- | --- | --- | --- |
| `js.runtime` | 0.2.2 | 4 | stable | — | Embedded QuickJS runtime with bar, menu, panel, and island APIs | Provide static text or built-in variables in plugin.ini |
| `theme.look` | 0.2.2 | 4 | stable | — | Declarative look_* theme customization keys | Omit look_* overrides on older hosts |
| `control.widget` | 0.2.2 | 4 | stable | — | Control Center widget tile, row, or button via control= | Expose actions through the top bar menu or panel |
| `replaces.module` | 0.2.2 | 4 | stable | — | Replace built-in top bar modules via replaces= | Render as a normal top bar plugin item |
| `search.provider` | 0.2.2 | 4 | stable | — | Contribute launcher search results via search=1 | Provide an interactive panel for manual lookup |
| `layer.host` | 0.2.3 | 5 | stable | `layer` | Desktop and top-level canvas layers via desk.layer | Render compact status in the bar, island, or panel |
| `layout.metrics` | 0.2.3 | 5 | stable | `layout` | Screen, Dock, and top bar geometry in space events | Use default centered or fixed relative placement |
| `icons.pack` | 0.2.4 | 6 | stable | — | Declarative icon packs via icons=, icon_app=, and icon_sys= | Use built-in glyphs or bundled plugin icons |
| `slot.tray-child` | 0.2.4 | 6 | stable | — | Declarative native tray child window slot via slot=tray_child | Provide a top bar text or panel plugin without native window embedding |
| `ipc.bridge` | 0.2.5 | 7 | stable | `ipc` | Local named pipe and WM_COPYDATA bridge plus peer hints | Operate standalone without external IPC |
| `dock.poke` | 0.2.6 | 8 | stable | `layer` | Dock item and bar part rectangles plus desk.dock.poke animation | Skip Dock icon bounce interactions |
| `layer.material` | 0.2.7 | 9 | stable | `layer` | Per-layer material, tint opacity, blur, and #RRGGBBAA canvas colors | Use opaque or hex #RRGGBB layer fills |
| `island.provider` | 0.2.7 | 10 | stable | `island` | Declarative Dynamic Island host via provides=island-host | Publish activities to the active island host |
| `commands.register` | 0.2.7 | 10 | stable | — | Plugin command registration via desk.commands.register | Expose triggers as menu or panel buttons |
| `bus.service` | 0.2.7 | 10 | stable | `bus` | Cross-plugin events and versioned RPC services via desk.plugins | Run locally without cross-plugin discovery |
| `sound.play` | 0.2.8 | 11 | stable | `sound` | Bundled WAV/MP3/OGG playback and speech synthesis | Notify silently without audio playback |
| `calendar.read` | 0.2.8 | 11 | stable | `calendar` | Read local calendar events via desk.calendar.events | Hide calendar rows or show a manual reminder |
| `spectrum.basic` | 0.2.8 | 11 | stable | `spectrum` | Legacy 5-band audio spectrum callback desk.media.onSpectrum(fn) | Fall back to a static or idle bar animation |
| `layer.visibility` | 0.3.0 | 12 | stable | `layer` | Occlusion, display power, fullscreen, and removal events for layers | Assume visible or throttle using space events |
| `media.progress` | 0.3.0 | 12 | stable | `media` | 1 Hz playback progress snapshot subscription via desk.media.onProgress | Poll desk.media.get() on a conservative timer |
| `media.cover` | 0.3.0 | 12 | stable | `media`, `layer` | Native album artwork cover canvas draw command and cover metadata | Draw a themed placeholder icon instead of cover art |
| `spectrum.detailed` | 0.3.0 | 12 | stable | `spectrum` | On-demand 4096-point RFFT spectrum (8-256 bands, up to 60 fps) | Use legacy 5-band spectrum.basic or static visuals |
| `spectrum.waveform` | 0.3.0 | 12 | stable | `spectrum`, `waveform` | 128-point audio waveform samples alongside detailed spectrum | Keep wave disabled and render frequency bands only |
| `canvas.commands` | 0.3.0 | 12 | stable | — | Extended canvas gradients, glow, rrect, curve, bars, rbars, mgrid, and curveu | Use basic rect, circle, and line canvas commands |

## 权限清单（Permissions，共 21 项）

| 权限 | 引入版本 | 最低旧 api | 状态 |
| --- | --- | --- | --- |
| `net` | 0.2.2 | 0+ | stable |
| `run` | 0.2.2 | 0+ | stable |
| `window` | 0.2.2 | 0+ | stable |
| `media` | 0.2.2 | 0+ | stable |
| `layer` | 0.2.3 | 5 | stable |
| `layout` | 0.2.3 | 5 | stable |
| `ipc` | 0.2.5 | 7 | stable |
| `bus` | 0.2.7 | 10 | stable |
| `audio` | 0.2.7 | 10 | stable |
| `clipboard` | 0.2.7 | 10 | stable |
| `apps` | 0.2.7 | 10 | stable |
| `files` | 0.2.7 | 10 | stable |
| `wallpaper` | 0.2.7 | 10 | stable |
| `island` | 0.2.7 | 10 | stable |
| `notifications` | 0.2.7 | 10 | stable |
| `manage` | 0.2.7 | 10 | stable |
| `devices` | 0.2.7 | 10 | stable |
| `sound` | 0.2.8 | 11 | stable |
| `calendar` | 0.2.8 | 11 | stable |
| `spectrum` | 0.2.8 | 11 | stable |
| `waveform` | 0.3.0 | 12 | stable |

## 商店能力标签（Store Capabilities，共 9 项）

`js` · `run` · `external-open` · `control` · `replaces` · `search` · `theme` · `slot` · `icons`
