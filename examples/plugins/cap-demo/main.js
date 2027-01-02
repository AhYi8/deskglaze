/// <reference path="../../../sdk/deskglaze.d.ts" />
// 演示如何区分「宿主具备能力」与「用户授予权限」，并在能力缺失时优雅降级。
const has = name => Boolean(desk.capabilities && desk.capabilities.has(name));
const hasSpectrum = has('spectrum.detailed') && desk.permissions.includes('spectrum');
const hasPreview = has('x-preview.demo');

if (hasSpectrum) {
  desk.bar({ text: 'CAP:LIVE' });
} else if (hasPreview) {
  desk.bar({ text: 'CAP:EXP' });
} else {
  desk.bar({ text: 'CAP:BASIC' });
}
desk.sub(`caps=${desk.capabilities ? desk.capabilities.list().length : 0}`);
