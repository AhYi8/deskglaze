// 插件能力注册表生成与校验工具（零依赖 Node 22）。
//   node tools/capabilities.mjs --write
//   node tools/capabilities.mjs --check
//   node tools/capabilities.mjs --sync <deskglaze-plugins 路径>
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const root = path.resolve(import.meta.dirname, '..');
const REG_PATH = path.join(root, 'sdk/capabilities.json');
const RS_OUT = path.join(root, 'src/plugin/capabilities.rs');
const DTS_PATH = path.join(root, 'sdk/deskglaze.d.ts');
const DOC_OUT = path.join(root, 'docs/capabilities.md');
const PLUGIN_RS = path.join(root, 'src/plugin.rs');
const CATALOG_RS = path.join(root, 'src/catalog.rs');

const CAP_STABLE = /^[a-z][a-z0-9]*(?:\.[a-z0-9-]+)+$/;
const CAP_EXP = /^x-[a-z][a-z0-9-]*(?:\.[a-z0-9-]+)*$/;
const SEMVER = /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)$/;
const STATUSES = new Set(['experimental', 'stable', 'deprecated']);

const DTS_BEGIN = '// BEGIN GENERATED:capabilities';
const DTS_END = '// END GENERATED:capabilities';
const MD_BEGIN = '<!-- BEGIN GENERATED:capabilities -->';
const MD_END = '<!-- END GENERATED:capabilities -->';

const lf = s => s.replaceAll('\r\n', '\n').replaceAll('\r', '\n');
const sha = s => createHash('sha256').update(lf(s)).digest('hex');

function parseList(src, re, label) {
  const m = src.match(re);
  if (!m) throw new Error(`找不到 ${label}`);
  const clean = m[1].replace(/\/\/.*$/gm, '').replace(/\/\*[\s\S]*?\*\//g, '');
  return [...clean.matchAll(/"([^"]+)"/g)].map(x => x[1]);
}

function validateRegistry(reg) {
  const errs = [];
  const bad = m => errs.push(m);
  if (!reg || typeof reg !== 'object') return ['capabilities.json 必须是对象'];
  if (reg.schemaVersion !== 1) bad('schemaVersion 必须为 1');
  if (!Number.isInteger(reg.frozenApi) || reg.frozenApi < 12) bad('frozenApi 必须是 >= 12 的整数');
  if (!Array.isArray(reg.permissions) || !reg.permissions.length) bad('permissions 不能为空');
  if (!Array.isArray(reg.storeCapabilities) || !reg.storeCapabilities.length) bad('storeCapabilities 不能为空');
  if (!Array.isArray(reg.capabilities) || !reg.capabilities.length) bad('capabilities 不能为空');
  if (errs.length) return errs;

  const permNames = new Set();
  for (const p of reg.permissions) {
    if (!/^[a-z][a-z0-9-]*$/.test(p?.name ?? '')) bad(`无效权限名: ${p?.name}`);
    if (permNames.has(p.name)) bad(`权限重复: ${p.name}`);
    permNames.add(p.name);
    if (!Number.isInteger(p.legacyApi) || p.legacyApi < 0) bad(`权限 ${p.name} 的 legacyApi 无效`);
    if (!SEMVER.test(p.since ?? '')) bad(`权限 ${p.name} 的 since 必须为 x.y.z`);
    if (!STATUSES.has(p.status)) bad(`权限 ${p.name} 的 status 无效`);
  }

  const storeSet = new Set();
  for (const c of reg.storeCapabilities) {
    if (!/^[a-z][a-z0-9-]*$/.test(c)) bad(`无效商店能力标签: ${c}`);
    if (storeSet.has(c)) bad(`商店能力标签重复: ${c}`);
    storeSet.add(c);
  }

  const capNames = new Set();
  for (const c of reg.capabilities) {
    if (typeof c?.name !== 'string') { bad('能力缺少 name'); continue; }
    if (capNames.has(c.name)) bad(`能力重复: ${c.name}`);
    capNames.add(c.name);
    if (!STATUSES.has(c.status)) bad(`能力 ${c.name} 的 status 无效`);
    const okName = c.status === 'experimental' ? CAP_EXP.test(c.name) : CAP_STABLE.test(c.name);
    if (!okName) bad(`能力名不符合命名规范 (${c.status}): ${c.name}`);
    if (!SEMVER.test(c.since ?? '')) bad(`能力 ${c.name} 的 since 必须为 x.y.z`);
    if (!Number.isInteger(c.legacyApi) || c.legacyApi < 0) bad(`能力 ${c.name} 的 legacyApi 无效`);
    if (!Array.isArray(c.permissions)) bad(`能力 ${c.name} 的 permissions 必须是数组`);
    else for (const p of c.permissions) if (!permNames.has(p)) bad(`能力 ${c.name} 引用了未知权限: ${p}`);
    if (!c.summary || typeof c.summary !== 'string') bad(`能力 ${c.name} 缺少 summary`);
    if (!c.fallback || typeof c.fallback !== 'string') bad(`能力 ${c.name} 缺少 fallback`);
    if (!c.docs || typeof c.docs !== 'string') bad(`能力 ${c.name} 缺少 docs`);
    if (c.deprecatedSince !== undefined && !SEMVER.test(c.deprecatedSince)) bad(`能力 ${c.name} 的 deprecatedSince 必须为 x.y.z`);
    if (c.removeAfter !== undefined && !SEMVER.test(c.removeAfter)) bad(`能力 ${c.name} 的 removeAfter 必须为 x.y.z`);
    if (c.replacement !== undefined && typeof c.replacement !== 'string') bad(`能力 ${c.name} 的 replacement 必须是字符串`);
  }
  for (const c of reg.capabilities) {
    if (c.replacement !== undefined && !capNames.has(c.replacement)) bad(`能力 ${c.name} 的 replacement 指向未知能力: ${c.replacement}`);
  }

  const pluginRs = lf(fs.readFileSync(PLUGIN_RS, 'utf8'));
  const apiMatch = pluginRs.match(/pub const API:\s*&str\s*=\s*"(\d+)";/);
  if (!apiMatch || Number(apiMatch[1]) !== reg.frozenApi) {
    bad(`src/plugin.rs API (${apiMatch?.[1] ?? '缺失'}) 与 capabilities.json frozenApi (${reg.frozenApi}) 不一致`);
  }
  const rsPerms = parseList(pluginRs, /pub const PERMISSIONS:\s*&\[&str\]\s*=\s*&\[([^\]]+)\]/, 'PERMISSIONS');
  const regPerms = reg.permissions.map(p => p.name);
  if (JSON.stringify(rsPerms) !== JSON.stringify(regPerms)) {
    bad(`src/plugin.rs PERMISSIONS 与 capabilities.json permissions 不一致`);
  }
  const platformCaps = parseList(pluginRs, /PLATFORM_CAPS:\s*&\[&str\]\s*=\s*&\[([^\]]+)\]/, 'PLATFORM_CAPS');
  for (const c of platformCaps) {
    if (!capNames.has(c)) bad(`src/plugin.rs PLATFORM_CAPS 引用了未知能力: ${c}`);
  }
  const catalogRs = lf(fs.readFileSync(CATALOG_RS, 'utf8'));
  const rsCaps = parseList(catalogRs, /const CAPS:\s*\[&str;\s*\d+\]\s*=\s*\[([^\]]+)\]/, 'CAPS');
  if (JSON.stringify(rsCaps) !== JSON.stringify(reg.storeCapabilities)) {
    bad(`src/catalog.rs CAPS 与 capabilities.json storeCapabilities 不一致`);
  }
  return errs;
}

function renderRust(reg) {
  const statusEnum = s => s === 'experimental' ? 'CapStatus::Experimental' : s === 'deprecated' ? 'CapStatus::Deprecated' : 'CapStatus::Stable';
  const rows = reg.capabilities.map(c => {
    const perms = c.permissions.map(p => `"${p}"`).join(', ');
    return `    CapDef { name: "${c.name}", since: "${c.since}", legacy_api: ${c.legacyApi}, status: ${statusEnum(c.status)}, perms: &[${perms}] },`;
  }).join('\n');
  return `// 由 tools/capabilities.mjs 根据 sdk/capabilities.json 自动生成，请勿手改。
#[allow(dead_code)]
pub const FROZEN_API: u32 = ${reg.frozenApi};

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
${rows}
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
`;
}

function renderDtsBlock(reg) {
  const perms = reg.permissions.map(p => `'${p.name}'`).join('|');
  const caps = reg.capabilities.map(c => `'${c.name}'`).join('|');
  return [
    DTS_BEGIN,
    `type DGPermission = ${perms};`,
    `type DGCapability = ${caps};`,
    `type DGCapStatus = 'experimental'|'stable'|'deprecated';`,
    DTS_END,
  ].join('\n');
}

function renderDoc(reg) {
  const permRows = reg.permissions.map(p => `| \`${p.name}\` | ${p.since} | ${p.legacyApi || '0+'} | ${p.status} |`).join('\n');
  const capRows = reg.capabilities.map(c => {
    const perms = c.permissions.length ? c.permissions.map(p => `\`${p}\``).join(', ') : '—';
    const note = c.status === 'deprecated'
      ? `deprecated${c.removeAfter ? ` (remove >= ${c.removeAfter})` : ''}${c.replacement ? ` -> \`${c.replacement}\`` : ''}`
      : c.status;
    return `| \`${c.name}\` | ${c.since} | ${c.legacyApi} | ${note} | ${perms} | ${c.summary} | ${c.fallback} |`;
  }).join('\n');
  return `<!-- 由 tools/capabilities.mjs 根据 sdk/capabilities.json 自动生成，请勿手改。 -->
# DeskGlaze 插件能力注册表

\`api=${reg.frozenApi}\` 已作为存量整数门槛**冻结**。后续新增能力不再上涨 \`api\` 整数；仅当发生破坏兼容的变更（移除接口或改变既有语义）时才会上涨，且必须提前至少 **2 个小版本** 标记为 \`deprecated\`，弃用期内旧接口与 \`requires=\` 保持可用。

## 使用方式

在 \`plugin.ini\` 中声明必需与可选能力：

\`\`\`ini
api=${reg.frozenApi}
requires=js.runtime
optional=spectrum.detailed,x-preview.demo
permissions=spectrum
\`\`\`

在 JS 插件中用 \`desk.capabilities.has(name)\` 做特性检测（与 \`desk.permissions.includes(perm)\` 正交，前者检测宿主能力，后者检测用户授权）。注意：\`has()\` 仅反映宿主是否支持该能力；若插件清单的 \`api < ${reg.frozenApi}\`，调用受 \`platform.js\` 门控的能力（\`spectrum.detailed\`、\`spectrum.waveform\`、\`media.progress\`、\`layer.visibility\`）前还必须在 \`requires=\` 或 \`optional=\` 中显式声明。完整示例见 [examples/plugins/cap-demo](../examples/plugins/cap-demo)。

准入门槛、命名生命周期、防能力暴增原则与存量插件策略见 [具名能力管理规范](./capability-governance.md)。

- **实验能力**（\`x-\` 前缀）：不承诺兼容，默认不计入宿主稳定支持集合，推荐写在 \`optional=\` 中。
- **弃用能力**（\`deprecated\`）：缓冲期内宿主仍视为支持，校验器仅提示警告。
- **旧客户端兼容**：商店构建 \`index-v2.json\` 时会根据 \`requires=\` 中各能力的最大 \`since\` 自动推导 \`minApp\`，避免旧客户端装到无法运行的新版本。

## 具名能力（Capabilities）

| 能力名 | 引入版本 | 对应旧 api | 状态 | 所需权限 | 说明 | 降级建议 |
| --- | --- | --- | --- | --- | --- | --- |
${capRows}

## 权限清单（Permissions，共 ${reg.permissions.length} 项）

| 权限 | 引入版本 | 最低旧 api | 状态 |
| --- | --- | --- | --- |
${permRows}

## 商店能力标签（Store Capabilities，共 ${reg.storeCapabilities.length} 项）

${reg.storeCapabilities.map(c => `\`${c}\``).join(' · ')}
`;
}

export function renderReadmeBlock(reg) {
  const perms = reg.permissions.map(p => `\`${p.name}\``).join('、');
  return [
    MD_BEGIN,
    `- 当前插件整数门槛冻结在 \`api=${reg.frozenApi}\`。历史规则：用了 \`js=\`、\`look_\`、\`replaces=\`、\`control=\` 或 \`search=\` 的写 \`api=4\`；\`layer\` / \`layout\` 写 \`api=5\`；\`icons=\` / \`icon_app=\` / \`icon_sys=\` 写 \`api=6\`；\`ipc\` 写 \`api=7\`；\`dock.items\` / \`bar.parts\` / \`desk.dock.poke\` 写 \`api=8\`；图层材质写 \`api=9\`；灵动岛提供者、原生扩展和多位置插件写 \`api=10\`；\`sound\` / \`calendar\` / \`spectrum\` 写 \`api=11\`；\`waveform\`、详细频谱、播放进度、图层可见性和扩展画布原语写 \`api=12\`。`,
    `- 后续新增能力请使用 \`requires=\`（必需）与 \`optional=\`（可选）声明具名能力，并在 JS 中用 \`desk.capabilities.has(name)\` 做特性检测；完整注册表见主仓 [docs/capabilities.md](https://github.com/perfree/deskglaze/blob/main/docs/capabilities.md)。`,
    `- 只声明真正用到的 \`permissions\`（共 ${reg.permissions.length} 项）：${perms}。`,
    MD_END,
  ].join('\n');
}

function replaceBlock(src, begin, end, block, fileLabel) {
  const a = src.indexOf(begin), b = src.indexOf(end);
  if (a < 0 || b < 0 || b < a) throw new Error(`${fileLabel} 缺少生成标记块 ${begin} ... ${end}`);
  return src.slice(0, a) + block + src.slice(b + end.length);
}

function main() {
  const args = process.argv.slice(2);
  const mode = args[0] ?? '--check';
  const rawReg = lf(fs.readFileSync(REG_PATH, 'utf8'));
  const reg = JSON.parse(rawReg);
  const errs = validateRegistry(reg);
  if (errs.length) {
    console.error(errs.map(e => `✗ ${e}`).join('\n'));
    process.exit(1);
  }

  const rsText = renderRust(reg);
  const dtsOld = lf(fs.readFileSync(DTS_PATH, 'utf8'));
  const dtsNew = replaceBlock(dtsOld, DTS_BEGIN, DTS_END, renderDtsBlock(reg), 'sdk/deskglaze.d.ts');
  const docText = renderDoc(reg);

  if (mode === '--write') {
    fs.writeFileSync(RS_OUT, rsText);
    fs.writeFileSync(DTS_PATH, dtsNew);
    fs.writeFileSync(DOC_OUT, docText);
    console.log('✓ 已生成 src/plugin/capabilities.rs、sdk/deskglaze.d.ts、docs/capabilities.md');
    return;
  }

  if (mode === '--sync') {
    const dest = args[1];
    if (!dest) throw new Error('用法: node tools/capabilities.mjs --sync <deskglaze-plugins 路径>');
    if (dtsOld !== dtsNew || !fs.existsSync(RS_OUT) || lf(fs.readFileSync(RS_OUT, 'utf8')) !== rsText || !fs.existsSync(DOC_OUT) || lf(fs.readFileSync(DOC_OUT, 'utf8')) !== docText) {
      throw new Error('主仓生成产物已过期，请先运行 node tools/capabilities.mjs --write 再同步');
    }
    const pluginsRoot = path.resolve(dest);
    const sdkDir = path.join(pluginsRoot, 'sdk');
    fs.mkdirSync(sdkDir, { recursive: true });
    fs.writeFileSync(path.join(sdkDir, 'capabilities.json'), rawReg);
    fs.writeFileSync(path.join(sdkDir, 'deskglaze.d.ts'), dtsNew);
    const tplDts = path.join(pluginsRoot, 'template/deskglaze.d.ts');
    if (fs.existsSync(tplDts)) fs.writeFileSync(tplDts, dtsNew);
    const git = (...a) => execFileSync('git', ['-C', root, ...a]).toString().trim();
    const dirty = git('status', '--porcelain', 'sdk/capabilities.json', 'sdk/deskglaze.d.ts');
    const source = {
      repo: 'perfree/deskglaze',
      commit: dirty ? null : git('rev-parse', 'HEAD'),
      files: {
        'capabilities.json': sha(rawReg),
        'deskglaze.d.ts': sha(dtsNew),
      },
    };
    fs.writeFileSync(path.join(sdkDir, 'SOURCE.json'), JSON.stringify(source, null, 2) + '\n');
    const readmePath = path.join(pluginsRoot, 'README.md');
    const readmeOld = lf(fs.readFileSync(readmePath, 'utf8'));
    const readmeNew = replaceBlock(readmeOld, MD_BEGIN, MD_END, renderReadmeBlock(reg), 'README.md');
    fs.writeFileSync(readmePath, readmeNew);
    console.log(`✓ 已同步能力注册表与类型定义到 ${pluginsRoot}`);
    return;
  }

  if (mode !== '--check') throw new Error(`未知参数: ${mode}`);
  const diffs = [];
  if (!fs.existsSync(RS_OUT) || lf(fs.readFileSync(RS_OUT, 'utf8')) !== rsText) diffs.push('src/plugin/capabilities.rs');
  if (dtsOld !== dtsNew) diffs.push('sdk/deskglaze.d.ts');
  if (!fs.existsSync(DOC_OUT) || lf(fs.readFileSync(DOC_OUT, 'utf8')) !== docText) diffs.push('docs/capabilities.md');
  if (diffs.length) {
    console.error(`✗ 生成产物已过期，请运行 node tools/capabilities.mjs --write：${diffs.join('、')}`);
    process.exit(1);
  }
  console.log(`✓ 能力注册表与生成产物一致（${reg.capabilities.length} 项能力、${reg.permissions.length} 项权限、api=${reg.frozenApi} 冻结）`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === import.meta.filename) {
  main();
}
