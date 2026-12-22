struct Params {
    size: vec4<u32>,
    flags: vec4<u32>,
    extra: vec4<u32>,
    color: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var y_cur: texture_2d<f32>;
@group(0) @binding(2) var u_cur: texture_2d<f32>;
@group(0) @binding(3) var v_cur: texture_2d<f32>;
@group(0) @binding(4) var y_prev: texture_2d<f32>;
@group(0) @binding(5) var u_prev: texture_2d<f32>;
@group(0) @binding(6) var v_prev: texture_2d<f32>;
@group(0) @binding(7) var y_next: texture_2d<f32>;
@group(0) @binding(8) var u_next: texture_2d<f32>;
@group(0) @binding(9) var v_next: texture_2d<f32>;
@group(0) @binding(10) var tex_sampler: sampler;
@group(0) @binding(11) var chroma_done: texture_2d<f32>;

const METHOD_WEAVE: u32 = 0u;
const METHOD_ADAPTIVE: u32 = 2u;

const FRAME_PREV: u32 = 0u;
const FRAME_CUR: u32 = 1u;
const FRAME_NEXT: u32 = 2u;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

fn luma_at(frame: u32, x: i32, y: i32) -> f32 {
    let p = vec2<i32>(clamp(x, 0, i32(params.size.x) - 1), clamp(y, 0, i32(params.size.y) - 1));
    if (frame == FRAME_PREV) {
        return textureLoad(y_prev, p, 0).r;
    }
    if (frame == FRAME_NEXT) {
        return textureLoad(y_next, p, 0).r;
    }
    return textureLoad(y_cur, p, 0).r;
}

fn chroma_at(frame: u32, x: i32, y: i32) -> vec2<f32> {
    let p = vec2<i32>(clamp(x, 0, i32(params.size.z) - 1), clamp(y, 0, i32(params.size.w) - 1));
    let planar = params.flags.z == 1u;
    if (frame == FRAME_PREV) {
        if (planar) {
            return vec2<f32>(textureLoad(u_prev, p, 0).r, textureLoad(v_prev, p, 0).r);
        }
        return textureLoad(u_prev, p, 0).rg;
    }
    if (frame == FRAME_NEXT) {
        if (planar) {
            return vec2<f32>(textureLoad(u_next, p, 0).r, textureLoad(v_next, p, 0).r);
        }
        return textureLoad(u_next, p, 0).rg;
    }
    if (planar) {
        return vec2<f32>(textureLoad(u_cur, p, 0).r, textureLoad(v_cur, p, 0).r);
    }
    return textureLoad(u_cur, p, 0).rg;
}

fn neighbour_rows(y: i32, h: i32) -> vec2<i32> {
    var above = y - 1;
    var below = y + 1;
    if (above < 0) {
        above = below;
    }
    if (below > h - 1) {
        below = above;
    }
    return vec2<i32>(max(above, 0), min(below, h - 1));
}

fn is_kept(y: i32) -> bool {
    return (y & 1) == i32(params.flags.x);
}

fn temporal_on() -> bool {
    return params.flags.y == METHOD_ADAPTIVE && params.flags.w == 1u;
}

fn earlier_missing() -> u32 {
    if (params.extra.x == 0u) {
        return FRAME_PREV;
    }
    return FRAME_CUR;
}

fn later_missing() -> u32 {
    if (params.extra.x == 0u) {
        return FRAME_CUR;
    }
    return FRAME_NEXT;
}

fn luma_value(x: i32, y: i32) -> f32 {
    let h = i32(params.size.y);
    if (params.flags.y == METHOD_WEAVE || is_kept(y)) {
        return luma_at(FRAME_CUR, x, y);
    }
    let rows = neighbour_rows(y, h);
    let above = luma_at(FRAME_CUR, x, rows.x);
    let below = luma_at(FRAME_CUR, x, rows.y);
    var best = 0;
    var best_cost = abs(above - below);
    for (var k = 0; k < 2; k = k + 1) {
        let d = 1 - 2 * k;
        let cost = abs(luma_at(FRAME_CUR, x + d, rows.x) - luma_at(FRAME_CUR, x - d, rows.y));
        if (cost < best_cost) {
            best_cost = cost;
            best = d;
        }
    }
    let spatial = 0.5 * (luma_at(FRAME_CUR, x + best, rows.x) + luma_at(FRAME_CUR, x - best, rows.y));
    if (!temporal_on()) {
        return spatial;
    }
    let before = luma_at(earlier_missing(), x, y);
    let after = luma_at(later_missing(), x, y);
    let predicted = 0.5 * (before + after);
    let missing_motion = 0.5 * abs(before - after);
    let back = 0.5 * (abs(luma_at(FRAME_PREV, x, rows.x) - above) + abs(luma_at(FRAME_PREV, x, rows.y) - below));
    let forward = 0.5 * (abs(luma_at(FRAME_NEXT, x, rows.x) - above) + abs(luma_at(FRAME_NEXT, x, rows.y) - below));
    let diff = max(missing_motion, max(back, forward)) * params.color.z;
    return clamp(spatial, predicted - diff, predicted + diff);
}

fn chroma_value(x: i32, y: i32) -> vec2<f32> {
    let h = i32(params.size.w);
    if (params.flags.y == METHOD_WEAVE || is_kept(y)) {
        return chroma_at(FRAME_CUR, x, y);
    }
    let rows = neighbour_rows(y, h);
    let above = chroma_at(FRAME_CUR, x, rows.x);
    let below = chroma_at(FRAME_CUR, x, rows.y);
    let spatial = 0.5 * (above + below);
    if (!temporal_on()) {
        return spatial;
    }
    let before = chroma_at(earlier_missing(), x, y);
    let after = chroma_at(later_missing(), x, y);
    let predicted = 0.5 * (before + after);
    let missing_motion = 0.5 * abs(before - after);
    let back = 0.5 * (abs(chroma_at(FRAME_PREV, x, rows.x) - above) + abs(chroma_at(FRAME_PREV, x, rows.y) - below));
    let forward = 0.5 * (abs(chroma_at(FRAME_NEXT, x, rows.x) - above) + abs(chroma_at(FRAME_NEXT, x, rows.y) - below));
    let all = max(missing_motion, max(back, forward));
    let diff = vec2<f32>(max(all.x, all.y)) * params.color.z;
    return clamp(spatial, predicted - diff, predicted + diff);
}

@fragment
fn fs_chroma(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = chroma_value(i32(pos.x), i32(pos.y));
    return vec4<f32>(uv.x, uv.y, 0.0, 1.0);
}

fn to_rgb(y: f32, u: f32, v: f32) -> vec3<f32> {
    var ys = y;
    var us = u - 0.5;
    var vs = v - 0.5;
    if (params.color.y < 0.5) {
        ys = (y - 0.0627) * 1.164;
        us = us * 1.138;
        vs = vs * 1.138;
    }
    var rgb: vec3<f32>;
    if (params.color.x > 0.5) {
        rgb = vec3<f32>(ys + 1.402 * vs, ys - 0.3441 * us - 0.7141 * vs, ys + 1.772 * us);
    } else {
        rgb = vec3<f32>(ys + 1.5748 * vs, ys - 0.1873 * us - 0.4681 * vs, ys + 1.8556 * us);
    }
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_luma(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let size = vec2<f32>(f32(params.size.x), f32(params.size.y));
    let c = textureSampleLevel(chroma_done, tex_sampler, pos.xy / size, 0.0).rg;
    return vec4<f32>(to_rgb(luma_value(i32(pos.x), i32(pos.y)), c.x, c.y), 1.0);
}
