struct FieldParams {
    field: vec4<u32>,
    planes: vec4<u32>,
};

@group(0) @binding(5) var y_prev: texture_2d<f32>;
@group(0) @binding(6) var u_prev: texture_2d<f32>;
@group(0) @binding(7) var v_prev: texture_2d<f32>;
@group(0) @binding(8) var<uniform> fields: FieldParams;

const FRAME_PREV: u32 = 0u;
const FRAME_CUR: u32 = 1u;
const METHOD_ADAPTIVE: u32 = 2u;
const DEPTH_8: u32 = 0u;
const DEPTH_10_IN_16: u32 = 1u;
const FRACTION_EPSILON: f32 = 0.0039;

fn kept_parity() -> i32 {
    return i32(fields.field.x);
}

fn adaptive() -> bool {
    return fields.field.y == METHOD_ADAPTIVE;
}

fn planar() -> bool {
    return fields.planes.x == 1u;
}

fn second_field() -> bool {
    return fields.field.w == 1u;
}

fn luma_size() -> vec2<i32> {
    return vec2<i32>(textureDimensions(y_texture));
}

fn chroma_size() -> vec2<i32> {
    return vec2<i32>(textureDimensions(u_texture));
}

fn luma_at(frame: u32, x: i32, y: i32) -> f32 {
    let size = luma_size();
    let p = vec2<i32>(clamp(x, 0, size.x - 1), clamp(y, 0, size.y - 1));
    if (frame == FRAME_PREV) {
        return textureLoad(y_prev, p, 0).r;
    }
    return textureLoad(y_texture, p, 0).r;
}

fn chroma_at(frame: u32, x: i32, y: i32) -> vec2<f32> {
    let size = chroma_size();
    let p = vec2<i32>(clamp(x, 0, size.x - 1), clamp(y, 0, size.y - 1));
    if (frame == FRAME_PREV) {
        if (planar()) {
            return vec2<f32>(textureLoad(u_prev, p, 0).r, textureLoad(v_prev, p, 0).r);
        }
        return textureLoad(u_prev, p, 0).rg;
    }
    if (planar()) {
        return vec2<f32>(textureLoad(u_texture, p, 0).r, textureLoad(v_texture, p, 0).r);
    }
    return textureLoad(u_texture, p, 0).rg;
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
    return (y & 1) == kept_parity();
}

fn earlier_missing() -> u32 {
    if (second_field()) {
        return FRAME_CUR;
    }
    return FRAME_PREV;
}

fn luma_value(x: i32, y: i32) -> f32 {
    if (is_kept(y)) {
        return luma_at(FRAME_CUR, x, y);
    }
    let rows = neighbour_rows(y, luma_size().y);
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
    if (!adaptive()) {
        return spatial;
    }
    let before = luma_at(earlier_missing(), x, y);
    let after = luma_at(FRAME_CUR, x, y);
    let predicted = 0.5 * (before + after);
    let missing_motion = 0.5 * abs(before - after);
    let back = 0.5 * (abs(luma_at(FRAME_PREV, x, rows.x) - above) + abs(luma_at(FRAME_PREV, x, rows.y) - below));
    let diff = max(missing_motion, back);
    return clamp(spatial, predicted - diff, predicted + diff);
}

fn chroma_value(x: i32, y: i32) -> vec2<f32> {
    if (is_kept(y)) {
        return chroma_at(FRAME_CUR, x, y);
    }
    let rows = neighbour_rows(y, chroma_size().y);
    let above = chroma_at(FRAME_CUR, x, rows.x);
    let below = chroma_at(FRAME_CUR, x, rows.y);
    let spatial = 0.5 * (above + below);
    if (!adaptive()) {
        return spatial;
    }
    let before = chroma_at(earlier_missing(), x, y);
    let after = chroma_at(FRAME_CUR, x, y);
    let predicted = 0.5 * (before + after);
    let missing_motion = 0.5 * abs(before - after);
    let back = 0.5 * (abs(chroma_at(FRAME_PREV, x, rows.x) - above) + abs(chroma_at(FRAME_PREV, x, rows.y) - below));
    let all = max(missing_motion, back);
    let diff = vec2<f32>(max(all.x, all.y));
    return clamp(spatial, predicted - diff, predicted + diff);
}

fn field_luma(tc: vec2<f32>) -> f32 {
    let p = tc * vec2<f32>(luma_size()) - 0.5;
    let base = floor(p);
    let f = p - base;
    let b = vec2<i32>(base);
    var top = luma_value(b.x, b.y);
    if (f.x > FRACTION_EPSILON) {
        top = mix(top, luma_value(b.x + 1, b.y), f.x);
    }
    if (f.y <= FRACTION_EPSILON) {
        return top;
    }
    var bottom = luma_value(b.x, b.y + 1);
    if (f.x > FRACTION_EPSILON) {
        bottom = mix(bottom, luma_value(b.x + 1, b.y + 1), f.x);
    }
    return mix(top, bottom, f.y);
}

fn field_chroma(tc: vec2<f32>) -> vec2<f32> {
    let p = tc * vec2<f32>(chroma_size()) - 0.5;
    let base = floor(p);
    let f = p - base;
    let b = vec2<i32>(base);
    var top = chroma_value(b.x, b.y);
    if (f.x > FRACTION_EPSILON) {
        top = mix(top, chroma_value(b.x + 1, b.y), f.x);
    }
    if (f.y <= FRACTION_EPSILON) {
        return top;
    }
    var bottom = chroma_value(b.x, b.y + 1);
    if (f.x > FRACTION_EPSILON) {
        bottom = mix(bottom, chroma_value(b.x + 1, b.y + 1), f.x);
    }
    return mix(top, bottom, f.y);
}

@fragment
fn fs_fields(in: VertexOutput) -> @location(0) vec4<f32> {
    let y = field_luma(in.tex_coord);
    let c = field_chroma(in.tex_coord);
    if (fields.planes.y == DEPTH_8) {
        return finish(yuv_to_rgb(y, c.x, c.y));
    }
    if (fields.planes.y == DEPTH_10_IN_16) {
        return finish(yuv10_to_rgb(y, c.x, c.y, YUV420P10_SCALE));
    }
    return finish(yuv10_to_rgb(y, c.x, c.y, P010_SCALE));
}
