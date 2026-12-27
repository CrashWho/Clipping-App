// Compositor: un quad per livello, posizionato in pixel del canvas, con
// correzione colore opzionale (esposizione, contrasto, saturazione,
// temperatura/tinta, LUT 3D, vignettatura).
cbuffer Layer : register(b0)
{
    float4 rect;    // x, y, larghezza, altezza (pixel del canvas, già scalati)
    float4 misc;    // rotazione (rad), opacità, larghezza e altezza del canvas
    float4 grade0;  // moltiplicatore esposizione, contrasto, saturazione, vignettatura
    float4 grade1;  // temperatura, tinta, intensità LUT, correzione attiva
    float4 lut_min; // dominio min della LUT, lato
    float4 lut_max; // dominio max della LUT, avanzamento tendina (−1 = nessuna)
};

Texture2D tex : register(t0);
Texture3D lut : register(t1);
SamplerState smp : register(s0);

struct VOut
{
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VOut vs_main(uint id : SV_VertexID)
{
    float2 uv = float2(id & 1, id >> 1);
    float2 center = rect.xy + rect.zw * 0.5;
    float2 o = (uv - 0.5) * rect.zw;
    float s, c;
    sincos(misc.x, s, c);
    float2 p = center + float2(o.x * c - o.y * s, o.x * s + o.y * c);
    VOut r;
    r.pos = float4(p.x / misc.z * 2.0 - 1.0, 1.0 - p.y / misc.w * 2.0, 0.0, 1.0);
    r.uv = uv;
    return r;
}

float3 grade(float3 rgb, float2 uv)
{
    rgb *= grade0.x;
    rgb = (rgb - 0.5) * grade0.y + 0.5;
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    rgb = lerp(luma.xxx, rgb, grade0.z);
    // Temperatura: rosso su e blu giù (caldo); tinta: verde giù (magenta).
    rgb *= float3(1.0 + 0.2 * grade1.x, 1.0 - 0.2 * grade1.y, 1.0 - 0.2 * grade1.x);
    rgb = saturate(rgb);
    if (grade1.z > 0.0)
    {
        float n = lut_min.w;
        float3 d = (rgb - lut_min.xyz) / max(lut_max.xyz - lut_min.xyz, 1e-5);
        // Centro dei texel: 0 → primo, 1 → ultimo.
        float3 coord = saturate(d) * ((n - 1.0) / n) + 0.5 / n;
        rgb = lerp(rgb, lut.SampleLevel(smp, coord, 0).rgb, grade1.z);
    }
    float r = length(uv - 0.5) * 1.41421356;
    rgb *= 1.0 - grade0.w * smoothstep(0.35, 1.0, r);
    return saturate(rgb);
}

// Colore del livello. Rimpicciolendo, un campione solo salterebbe dei pixel
// (bordi e scritte che tremano): si fa la media di quelli coperti.
float4 layer_color(float2 uv)
{
    float2 dx = ddx(uv);
    float2 dy = ddy(uv);
    float w, h;
    tex.GetDimensions(w, h);
    float2 size = float2(w, h);
    float ratio = max(length(dx * size), length(dy * size));
    int n = (int)clamp(ceil(ratio - 0.05), 1.0, 6.0);
    float4 sum = 0.0;
    for (int y = 0; y < n; y++)
    {
        for (int x = 0; x < n; x++)
        {
            float2 o = (float2(x, y) + 0.5) / n - 0.5;
            sum += tex.SampleLevel(smp, uv + dx * o.x + dy * o.y, 0);
        }
    }
    return sum / (n * n);
}

float4 ps_main(VOut i) : SV_Target
{
    float4 c = layer_color(i.uv);
    if (grade1.w > 0.0)
    {
        c.rgb = grade(c.rgb, i.uv);
    }
    if (lut_max.w >= 0.0)
    {
        // Tendina: bordo morbido largo il 10% che attraversa il livello.
        const float soft = 0.1;
        float edge = lut_max.w * (1.0 + soft);
        c.a *= 1.0 - smoothstep(edge - soft, edge, i.uv.x);
    }
    // Alpha premoltiplicata: blend ONE / INV_SRC_ALPHA.
    return float4(c.rgb * c.a, c.a) * misc.y;
}
