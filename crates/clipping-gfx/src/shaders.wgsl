// Compositor (Linux, wgpu): stesso shader di shaders.hlsl. Un quad per
// livello, posizionato in pixel del canvas, con correzione colore opzionale
// (esposizione, contrasto, saturazione, temperatura/tinta, LUT 3D,
// vignettatura) e tendina.

struct Layer {
    rect: vec4<f32>,    // x, y, larghezza, altezza (pixel del canvas, già scalati)
    misc: vec4<f32>,    // rotazione (rad), opacità, larghezza e altezza del canvas
    grade0: vec4<f32>,  // moltiplicatore esposizione, contrasto, saturazione, vignettatura
    grade1: vec4<f32>,  // temperatura, tinta, intensità LUT, correzione attiva
    lut_min: vec4<f32>, // dominio min della LUT, lato
    lut_max: vec4<f32>, // dominio max della LUT, avanzamento tendina (−1 = nessuna)
};

@group(0) @binding(0) var<uniform> layer: Layer;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var lut: texture_3d<f32>;
@group(0) @binding(3) var smp: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) id: u32) -> VOut {
    let uv = vec2<f32>(f32(id & 1u), f32(id >> 1u));
    let center = layer.rect.xy + layer.rect.zw * 0.5;
    let o = (uv - 0.5) * layer.rect.zw;
    let s = sin(layer.misc.x);
    let c = cos(layer.misc.x);
    let p = center + vec2<f32>(o.x * c - o.y * s, o.x * s + o.y * c);
    var r: VOut;
    r.pos = vec4<f32>(p.x / layer.misc.z * 2.0 - 1.0, 1.0 - p.y / layer.misc.w * 2.0, 0.0, 1.0);
    r.uv = uv;
    return r;
}

fn grade(rgb_in: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {
    var rgb = rgb_in * layer.grade0.x;
    rgb = (rgb - 0.5) * layer.grade0.y + 0.5;
    let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    rgb = mix(vec3<f32>(luma), rgb, layer.grade0.z);
    // Temperatura: rosso su e blu giù (caldo); tinta: verde giù (magenta).
    rgb = rgb * vec3<f32>(1.0 + 0.2 * layer.grade1.x, 1.0 - 0.2 * layer.grade1.y, 1.0 - 0.2 * layer.grade1.x);
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if (layer.grade1.z > 0.0) {
        let n = layer.lut_min.w;
        let d = (rgb - layer.lut_min.xyz) / max(layer.lut_max.xyz - layer.lut_min.xyz, vec3<f32>(1e-5));
        // Centro dei texel: 0 → primo, 1 → ultimo.
        let coord = clamp(d, vec3<f32>(0.0), vec3<f32>(1.0)) * ((n - 1.0) / n) + 0.5 / n;
        rgb = mix(rgb, textureSampleLevel(lut, smp, coord, 0.0).rgb, layer.grade1.z);
    }
    let r = length(uv - 0.5) * 1.41421356;
    rgb = rgb * (1.0 - layer.grade0.w * smoothstep(0.35, 1.0, r));
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

// Colore del livello. Rimpicciolendo, un campione solo salterebbe dei pixel
// (bordi e scritte che tremano): si fa la media di quelli coperti.
fn layer_color(uv: vec2<f32>) -> vec4<f32> {
    let dx = dpdx(uv);
    let dy = dpdy(uv);
    let size = vec2<f32>(textureDimensions(tex));
    let ratio = max(length(dx * size), length(dy * size));
    let n = i32(clamp(ceil(ratio - 0.05), 1.0, 6.0));
    var sum = vec4<f32>(0.0);
    for (var y = 0; y < n; y++) {
        for (var x = 0; x < n; x++) {
            let o = (vec2<f32>(f32(x), f32(y)) + 0.5) / f32(n) - 0.5;
            sum += textureSampleLevel(tex, smp, uv + dx * o.x + dy * o.y, 0.0);
        }
    }
    return sum / f32(n * n);
}

@fragment
fn fs_main(i: VOut) -> @location(0) vec4<f32> {
    var c = layer_color(i.uv);
    // La LUT si campiona sempre (uniformità del flusso), si usa solo se attiva.
    let graded = grade(c.rgb, i.uv);
    if (layer.grade1.w > 0.0) {
        c = vec4<f32>(graded, c.a);
    }
    if (layer.lut_max.w >= 0.0) {
        // Tendina: bordo morbido largo il 10% che attraversa il livello.
        let soft = 0.1;
        let edge = layer.lut_max.w * (1.0 + soft);
        c.a = c.a * (1.0 - smoothstep(edge - soft, edge, i.uv.x));
    }
    // Alpha premoltiplicata: blend ONE / ONE_MINUS_SRC_ALPHA.
    return vec4<f32>(c.rgb * c.a, c.a) * layer.misc.y;
}
