// 液态玻璃光学边缘折射着色器（编译期预编译进二进制，运行时零 d3dcompiler 依赖）。
// 仅渲染外缘 band 环形带（CPU 侧 ScissorRect 镂空平坦中心），中心透出系统 HostBackdropBrush 零拷贝模糊。
// 光学模型：单调 C2 凸弯月面折射（消除 180° 回折钩影）+ 曲率驱动色散 + 双瓣菲涅尔高光 + 内侧焦散与玻璃厚度暗槽。
Texture2D t : register(t0);
SamplerState s : register(s0);

cbuffer C : register(b0) {
    float4 box;      // (x, y, w, h) 交换链物理像素
    float2 off;      // 交换链左上角相对源纹理左上角的物理像素偏移
    float2 inv_tex;  // 1.0 / 源纹理尺寸（消除每采样除法）
    float rad;       // 圆角半径（物理像素）
    float band;      // 折射边缘带宽（物理像素）
    float push;      // 最大法向内弯折射位移（物理像素）
    float blur;      // 边缘柔化强度 0..1
    float edge;      // 高光与轮廓强弱（跟随用户「边框」滑块）
    float dark;      // 0 浅色 / 1 深色
    float2 max_uv;   // 有效条带像素边界（减去半像素，避免采样到扩容空白 padding）
};

float4 vs(uint i : SV_VertexID) : SV_Position {
    return float4(i == 1 ? 3.0 : -1.0, i == 2 ? -3.0 : 1.0, 0.0, 1.0);
}

float sd(float2 p) {
    float2 h = box.zw * 0.5;
    float2 q = abs(p - box.xy - h) - h + rad;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rad;
}

float3 at(float2 q) {
    return t.SampleLevel(s, clamp((q + off) * inv_tex, float2(0.0, 0.0), max_uv), 0.0).rgb;
}

// 5-tap 对角柔化核（比十字核在斜向高反差边缘更少锯齿，采样数相同）
float3 sample_soft(float2 q, float r) {
    if (r < 0.20) return at(q);
    float3 c = at(q) * 0.28;
    float d = r * 0.7071;
    c += at(q + float2( d,  d)) * 0.18;
    c += at(q + float2(-d,  d)) * 0.18;
    c += at(q + float2( d, -d)) * 0.18;
    c += at(q + float2(-d, -d)) * 0.18;
    return c;
}

float4 ps(float4 v : SV_Position) : SV_Target {
    float2 p = v.xy;
    float d = -sd(p);
    float cov = saturate(d + 0.5);
    if (cov <= 0.0) discard;

    float e = 1.0 - saturate(d / max(band, 1.0));
    if (e <= 0.002) discard;

    // 外法线（从内指向外），采样沿 -n 向内收拢形成凸透镜放大弯折
    float2 n = float2(
        sd(p + float2(0.5, 0.0)) - sd(p - float2(0.5, 0.0)),
        sd(p + float2(0.0, 0.5)) - sd(p - float2(0.0, 0.5))
    );
    n /= max(length(n), 0.001);

    // 严格单调光滑弯月面折射曲线：默认 power=1.0 时 dy_src/dd = 1 - 0.88*e >= 0.12 > 0，
    // 在玻璃外唇产生约 8× 的连续光学放大弯折，彻底消除回折钩影（U 形重影）与接缝
    float e2 = e * e;
    float m = push * e2;
    float2 sp = p - n * m;

    // 外唇锐利透亮（呈现真实折射弯曲），向内逐渐柔化并融进 DWM HostBackdrop 磨砂中心
    float frost = 1.0 - smoothstep(0.28, 0.90, e);
    float rblur = blur * (0.25 + 3.6 * frost);
    float3 c = sample_soft(sp, rblur);

    // 曲率驱动的细腻棱镜色散（仅在高曲率亮缘显现，平坦底色无彩边）
    if (m > 0.35) {
        float disp_w = 0.72 * e2;
        float2 disp = n * (m * 0.18);
        c.r = lerp(c.r, at(sp + disp).r, disp_w);
        c.b = lerp(c.b, at(sp - disp).b, disp_w);
    }

    // 玻璃通透度提纯：略增鲜度与轻微提亮，避免在暗壁纸上发灰
    float l = dot(c, float3(0.2126, 0.7152, 0.0722));
    c = saturate(l + (c - l) * 1.30);
    c += (dark > 0.5 ? 0.032 : 0.055) * smoothstep(0.32, 1.0, e);

    // 柔和玻璃厚度暗槽（克制防发灰）+ 内唇焦散微光
    float groove = smoothstep(0.18, 0.52, e) * (1.0 - smoothstep(0.55, 0.86, e));
    c *= 1.0 - groove * (dark > 0.5 ? 0.07 : 0.04);
    float caustic = smoothstep(0.66, 0.86, e) * (1.0 - smoothstep(0.87, 0.99, e));
    c += caustic * (dark > 0.5 ? 0.09 : 0.11) * edge;

    // 物理感菲涅尔反射 + 左上主光 / 右下反弹光双瓣高光（深色背景上依然雕塑感清晰）
    float k_edge = saturate(edge);
    float rim_thin = smoothstep(0.86, 0.99, e);
    float rim_bloom = smoothstep(0.58, 0.97, e);
    float fresnel = pow(e, 3.0);
    float g = dot(n, float2(-0.34, -0.9404));
    float key_spec = pow(saturate(g), 2.0) * (0.56 * rim_thin + 0.14 * rim_bloom);
    float bounce_spec = pow(saturate(-g), 2.2) * (0.34 * rim_thin + 0.08 * rim_bloom);
    float wrap = (0.16 + 0.14 * fresnel) * rim_thin;
    float spec = (key_spec + bounce_spec + wrap) * k_edge * (dark > 0.5 ? 0.94 : 1.05);
    c = lerp(c, float3(1.0, 1.0, 1.0), saturate(spec));

    // 外缘 0.7px 极细深色收边，提高亮/暗壁纸边缘轮廓清晰度
    float hair = (1.0 - smoothstep(0.0, 1.10, d)) * k_edge * (dark > 0.5 ? 0.30 : 0.14);
    c *= 1.0 - hair;

    // 宽过渡混合进中心 DWM HostBackdrop：外唇全折射不浑浊，内缘完全无接缝
    float blend_in = smoothstep(0.0, 0.84, e);
    float a = cov * saturate(blend_in * 0.98 + rim_thin * 0.28 * k_edge);
    return float4(saturate(c) * a, a);
}
