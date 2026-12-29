// Both passes operate on the original RGB code values. The final cubic
// presentation shader handles conversion to the sRGB surface.
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var result: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var bilinear: sampler;

fn pixel(p: vec2i) -> vec3f {
    return textureLoad(source, clamp(p, vec2i(0), vec2i(textureDimensions(source)) - 1), 0).rgb;
}

fn luma(c: vec3f) -> f32 {
    return dot(c, vec3f(0.299, 0.587, 0.114));
}

fn tap(uv: vec2f) -> vec3f {
    return textureSampleLevel(source, bilinear, uv, 0.0).rgb;
}

// FXAA with a bounded directional search. Reject wide samples that
// cross a second edge and retain some of the original thin strokes.
fn antialias(p: vec2i) -> vec3f {
    let center = pixel(p);
    let nw = luma(pixel(p + vec2i(-1,-1)));
    let ne = luma(pixel(p + vec2i( 1,-1)));
    let sw = luma(pixel(p + vec2i(-1, 1)));
    let se = luma(pixel(p + vec2i( 1, 1)));
    let low = min(luma(center), min(min(nw, ne), min(sw, se)));
    let high = max(luma(center), max(max(nw, ne), max(sw, se)));
    if high - low < max(0.04, high * 0.125) { return center; }

    let dir = vec2f((sw + se) - (nw + ne), (nw + sw) - (ne + se));
    let bias = max((nw + ne + sw + se) / 32.0, 1.0 / 128.0);
    let size = vec2f(textureDimensions(source));
    let step_uv = clamp(dir / (min(abs(dir.x), abs(dir.y)) + bias), vec2f(-8), vec2f(8)) / size;
    let uv = (vec2f(p) + 0.5) / size;
    let narrow = 0.5 * (tap(uv - step_uv / 6.0) + tap(uv + step_uv / 6.0));
    let wide = 0.5 * narrow + 0.25 * (tap(uv - step_uv * 0.5) + tap(uv + step_uv * 0.5));
    let y = luma(wide);
    // Limit displacement on high-contrast strokes, where a long search
    // can otherwise pick up an adjacent bar of the same glyph.
    let n = luma(pixel(p + vec2i(0,-1)));
    let s = luma(pixel(p + vec2i(0, 1)));
    let w = luma(pixel(p + vec2i(-1,0)));
    let e = luma(pixel(p + vec2i( 1,0)));
    let contrast = max(high, max(max(n,s), max(w,e))) - min(low, min(min(n,s), min(w,e)));
    let strength = mix(0.75, 0.08, smoothstep(0.25, 0.6, contrast));
    let filtered = select(wide, narrow, y < low || y > high);
    return mix(center, filtered, strength);
}

@compute @workgroup_size(8, 8)
fn fxaa(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= textureDimensions(source)) { return; }
    textureStore(result, id.xy, vec4f(antialias(vec2i(id.xy)), 1.0));
}

// Contrast adaptive sharpening (CAS), no scaling. Use a common weight
// for RGB to avoid colored outlines on high-contrast glyphs.
@compute @workgroup_size(8, 8)
fn cas(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= textureDimensions(source)) { return; }
    let p = vec2i(id.xy);
    let c = pixel(p);
    let n = pixel(p + vec2i(0,-1));
    let s = pixel(p + vec2i(0, 1));
    let w = pixel(p + vec2i(-1,0));
    let e = pixel(p + vec2i( 1,0));
    let lo = min(c, min(min(n,s), min(w,e)));
    let hi = max(c, max(max(n,s), max(w,e)));
    let amp = sqrt(saturate(min(lo, 1.0 - hi) / max(hi, vec3f(0.0001))));
    let weight = -luma(amp) / 6.5;
    let sharp = (c + weight * (n+s+w+e)) / (1.0 + 4.0 * weight);
    textureStore(result, id.xy, vec4f(clamp(sharp, lo, hi), 1.0));
}
