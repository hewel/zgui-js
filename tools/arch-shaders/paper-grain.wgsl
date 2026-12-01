struct Params { strength: f32 }

fn noise(cell: vec2<u32>) -> f32 {
    var n = cell.x * 0x9e3779b9u + cell.y * 0x85ebca6bu;
    n = (n ^ (n >> 16u)) * 0x21f0aaadu;
    n = (n ^ (n >> 15u)) * 0x735a2d97u;
    return f32((n ^ (n >> 15u)) >> 8u) / 16777216.0;
}

fn apply(in: ShaderInput, p: Params, tex: texture_2d<f32>, s: sampler, region: FilterSource) -> vec4<f32> {
    let paper = source_at(tex, s, region, in.local);
    let xy = in.local / in.scale;
    let fine = noise(vec2<u32>(floor(xy)));
    let fiber = noise(vec2<u32>(floor(vec2<f32>((xy.x + 0.4 * xy.y) / 5.0, xy.y))));
    let grain = mix(fine, fiber, 0.35);
    let rgb = paper.rgb + vec3<f32>(p.strength * grain * paper.a);
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(paper.a)), paper.a);
}
