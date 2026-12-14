use std::{
    collections::HashSet,
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
};

use naga::front::wgsl;
use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};
use naga::{Module, Scalar, ShaderStage, TypeInner, VectorSize};
use serde::{Deserialize, Deserializer};
use zgui_render_wgpu::{EffectProgram, ParamsLayout};
use zgui_scene::{MAX_PARAMS_BYTES, ShaderField, ShaderMode, ShaderParams, ShaderReads};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Paint,
    Coverage,
    Filter,
}

impl From<Mode> for ShaderMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Paint => Self::Paint,
            Mode::Coverage => Self::Coverage,
            Mode::Filter => Self::Filter,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    mode: Mode,
    path: PathBuf,
    #[serde(default, deserialize_with = "present_reach")]
    reach: Option<f64>,
}

// Omission is meaningful; JSON null is not a distance.
fn present_reach<'de, D: Deserializer<'de>>(value: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(value).map(Some)
}

#[derive(Debug)]
struct Params {
    size: usize,
    fields: Vec<(String, usize)>,
}

#[derive(Debug)]
struct Compiled {
    params: Params,
    representation: Vec<u8>,
}

/// Registers the trusted startup manifest after validating every effect without a GPU.
///
/// # Errors
/// Returns an error for unreadable files, invalid manifest entries, or invalid effect modules.
pub(super) fn load(path: &Path) -> io::Result<()> {
    let json = fs::read_to_string(path)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    let entries = manifest_entries(path, &json)?;
    let directory = path.parent().unwrap_or(Path::new(""));
    let effects = entries
        .into_iter()
        .map(|entry| {
            let shader_path = directory.join(entry.path);
            let label = || format!("shader {:?} ({}):", entry.name, shader_path.display());
            let snippet = fs::read_to_string(&shader_path)
                .map_err(|error| io::Error::new(error.kind(), format!("{} {error}", label())))?;
            let mode = ShaderMode::from(entry.mode);
            let compiled = compile(mode, &snippet).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{} {error}", label()))
            })?;
            Ok((
                entry.name,
                mode,
                entry.reach.unwrap_or(0.0) as f32,
                compiled,
            ))
        })
        .collect::<io::Result<Vec<_>>>()?;

    for (name, mode, reach, compiled) in effects {
        // Registry entries live for the process, across every capture and device.
        let name: &'static str = name.leak();
        let fields: &'static [ShaderField] = compiled
            .params
            .fields
            .into_iter()
            .map(|(name, offset)| ShaderField {
                name: name.leak(),
                offset,
                size: size_of::<f32>(),
            })
            .collect::<Vec<_>>()
            .leak();
        let id = zgui_scene::declare_shader(name, mode, ShaderReads::NOTHING, fields, reach);
        zgui_render_wgpu::declare(
            id,
            EffectProgram {
                mode,
                label: name,
                representation: compiled.representation.leak(),
                // Naga reflection is the layout authority here. There is no separate Rust struct
                // to check against the legacy text parser used by native shader! declarations.
                source: "",
                params: ParamsLayout {
                    size: compiled.params.size,
                    fields,
                },
            },
        );
    }
    Ok(())
}

fn manifest_entries(path: &Path, json: &str) -> io::Result<Vec<Entry>> {
    let invalid = |message| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("shader manifest {}: {message}", path.display()),
        )
    };
    let entries: Vec<Entry> =
        serde_json::from_str(json).map_err(|error| invalid(error.to_string()))?;
    let mut names = HashSet::with_capacity(entries.len());
    for entry in &entries {
        let invalid_entry = |message: &str| invalid(format!("shader {:?}: {message}", entry.name));
        if !valid_name(&entry.name) {
            return Err(invalid_entry(
                "expected a non-reserved ASCII CSS identifier",
            ));
        }
        if !names.insert(entry.name.as_str()) || zgui_scene::shader_named(&entry.name).is_some() {
            return Err(invalid_entry("duplicate effect name"));
        }
        if entry.path.as_os_str().is_empty() || entry.path.is_absolute() {
            return Err(invalid_entry("path must be relative to the manifest"));
        }
        if let Some(reach) = entry.reach {
            if !matches!(entry.mode, Mode::Filter) {
                return Err(invalid_entry("reach is only allowed for filter effects"));
            }
            if !(0.0..=f64::from(f32::MAX)).contains(&reach) {
                return Err(invalid_entry(
                    "reach must be a finite, nonnegative f32 distance in CSS pixels",
                ));
            }
        }
    }
    Ok(entries)
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.strip_prefix('-').unwrap_or(name).bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && ![
            "none",
            "initial",
            "inherit",
            "unset",
            "revert",
            "revert-layer",
            "default",
        ]
        .iter()
        .any(|keyword| name.eq_ignore_ascii_case(keyword))
}

fn compile(mode: ShaderMode, snippet: &str) -> Result<Compiled, String> {
    let vocabulary: &[&str] = if mode.is_primitive() {
        &zgui_wgsl::EFFECT_VOCABULARY
    } else {
        &[zgui_wgsl::EFFECT_PRELUDE]
    };
    let mut source = String::new();
    for part in vocabulary {
        source.push_str(zgui_wgsl::part(part));
        source.push('\n');
    }
    let start = source.len();
    source.push_str(snippet);
    let snippet_range = start..source.len();
    source.push('\n');
    for part in zgui_wgsl::epilogue(mode) {
        source.push_str(zgui_wgsl::part(part));
        source.push('\n');
    }
    let (module, custom_params) = parse(&mut source)?;
    // The renderer cannot enable extra shader features for an effect, even if an adapter happens
    // to support them. Validate against the core interface, not all of Naga's extensions.
    let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .map_err(|error| {
            format!(
                "invalid WGSL:\n{}",
                error.emit_to_string_with_path(&source, "assembled WGSL")
            )
        })?;
    check_interface(&module, &info, mode, snippet_range)?;
    let params = reflect_params(&module, custom_params)?;
    let representation = bincode::serialize(&module)
        .map_err(|error| format!("could not encode validated WGSL: {error}"))?;
    Ok(Compiled {
        params,
        representation,
    })
}

fn parse(source: &mut String) -> Result<(Module, bool), String> {
    let mut parser = wgsl::Frontend::new();
    let original = match parser.parse(source) {
        Ok(module) => return Ok((module, true)),
        Err(error) => error,
    };
    // Use Naga to distinguish a real declaration from one in a comment, and to allow ordinary
    // WGSL formatting such as an interleaved comment between `struct` and `Params`.
    let default_start = source.len();
    source.push_str("struct Params { unused: vec4<f32> }\n");
    match parser.parse(source) {
        Ok(module) => Ok((module, false)),
        Err(with_default) => {
            // If the dummy type collided with a supplied declaration, show the original error.
            let error = if with_default.labels().any(|(span, _)| {
                span.to_range()
                    .is_some_and(|range| range.start >= default_start)
            }) {
                original
            } else {
                with_default
            };
            Err(format!(
                "could not parse WGSL:\n{}",
                error.emit_to_string_with_path(source, "assembled WGSL")
            ))
        }
    }
}

fn check_interface(
    module: &Module,
    info: &ModuleInfo,
    mode: ShaderMode,
    snippet: Range<usize>,
) -> Result<(), String> {
    let expected_stages = [
        (ShaderStage::Vertex, zgui_wgsl::vertex_entry(mode)),
        (ShaderStage::Fragment, zgui_wgsl::fragment_entry(mode)),
    ];
    if module.entry_points.len() != expected_stages.len()
        || !expected_stages.iter().all(|&(stage, name)| {
            module
                .entry_points
                .iter()
                .any(|entry| entry.stage == stage && entry.name == name)
        })
    {
        return Err(
            "WGSL snippets cannot add shader stages; use the mode's effect function".into(),
        );
    }
    if !module.overrides.is_empty() {
        return Err("WGSL snippets cannot declare pipeline overrides".into());
    }
    let entry = zgui_wgsl::entry(mode);
    let (handle, function) = module
        .functions
        .iter()
        .find(|(_, function)| function.name.as_deref() == Some(entry))
        .ok_or_else(|| format!("WGSL snippet must declare `{entry}`"))?;
    // The framework's generated call covers the full argument signature. Check the exact result
    // too, even if some future wrapper can accept more than one result type.
    let result = function
        .result
        .as_ref()
        .map(|result| &module.types[result.ty].inner);
    let expected = match mode {
        ShaderMode::Coverage => TypeInner::Scalar(Scalar::F32),
        ShaderMode::Paint | ShaderMode::Filter => TypeInner::Vector {
            size: VectorSize::Quad,
            scalar: Scalar::F32,
        },
    };
    if result != Some(&expected) {
        return Err(format!("WGSL snippet has an invalid `{entry}` result type"));
    }
    for (global_handle, global) in module.global_variables.iter() {
        let Some(binding) = &global.binding else {
            continue;
        };
        if module
            .global_variables
            .get_span(global_handle)
            .to_range()
            .is_some_and(|range| snippet.contains(&range.start))
        {
            return Err(format!(
                "WGSL snippets cannot declare resource bindings (@group({}) @binding({}))",
                binding.group, binding.binding
            ));
        }
        if !info[handle][global_handle].is_empty() {
            return Err(format!(
                "`{entry}` must take shader inputs through its arguments, not read framework bindings"
            ));
        }
    }
    Ok(())
}

fn reflect_params(module: &Module, custom_params: bool) -> Result<Params, String> {
    let Some(TypeInner::Struct { members, span }) = module
        .types
        .iter()
        .find(|(_, ty)| ty.name.as_deref() == Some("ShaderParams"))
        .map(|(_, ty)| &ty.inner)
    else {
        return Err("WGSL module has no effect uniform block".into());
    };
    let user = members
        .iter()
        .find(|member| member.name.as_deref() == Some("user"))
        .ok_or("WGSL module has no user parameter block")?;
    let host_size = ShaderParams::BYTES;
    if user.offset as usize != host_size - MAX_PARAMS_BYTES || *span as usize != host_size {
        return Err("WGSL `Params` alignment does not fit the effect uniform block".into());
    }
    if !custom_params {
        return Ok(Params {
            size: 0,
            fields: Vec::new(),
        });
    }
    let ty = &module.types[user.ty];
    let TypeInner::Struct { members, span } = &ty.inner else {
        return Err("WGSL must declare parameters as `struct Params`".into());
    };
    if ty.name.as_deref() != Some("Params") {
        return Err("WGSL must declare parameters as `struct Params`".into());
    }
    let size = *span as usize;
    if size > MAX_PARAMS_BYTES {
        return Err(format!(
            "WGSL `Params` takes {size} bytes; at most {MAX_PARAMS_BYTES} fit"
        ));
    }
    let width = size_of::<f32>();
    let mut fields = Vec::with_capacity(members.len());
    for member in members {
        let name = member
            .name
            .as_ref()
            .ok_or("WGSL `Params` members must be named")?;
        if module.types[member.ty].inner != TypeInner::Scalar(Scalar::F32) {
            return Err(format!("WGSL `Params.{name}` must be an `f32` scalar"));
        }
        let offset = member.offset as usize;
        if member.binding.is_some() || !offset.is_multiple_of(width) || offset + width > size {
            return Err(format!(
                "WGSL `Params.{name}` has an invalid uniform layout"
            ));
        }
        fields.push((name.clone(), offset));
    }
    Ok(Params { size, fields })
}

#[cfg(test)]
mod tests {
    use super::{ShaderMode, compile, manifest_entries};
    use std::path::Path;

    const PAINT: &str = "
        fn shade(input: ShaderInput, params: Params) -> vec4<f32> {
            return vec4<f32>(0.0);
        }
    ";

    #[test]
    fn shader_clock_tracks_prepared_time_across_scaled_captures() {
        use zgui_static_render::{
            Extent, FrameTime, PrepareOptions, PreparedLayout, RasterOptions, RasterPixels,
            Rasterizer, ResourceConfig, ResourceSet, StaticNode, Tag,
        };
        let dir = std::env::temp_dir().join(format!("static-clock-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("clock.wgsl"),
            r#"
            fn shade(in: ShaderInput, p: Params) -> vec4<f32> {
                return vec4<f32>(in.time, in.delta, in.scale / 4.0, 1.0);
            }"#,
        )
        .unwrap();
        let manifest = dir.join("effects.json");
        std::fs::write(
            &manifest,
            r#"[{"name":"clock","mode":"paint","path":"clock.wgsl"}]"#,
        )
        .unwrap();
        super::load(&manifest).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        let resources = ResourceSet::load(ResourceConfig::default()).unwrap();
        let mut gpu = Rasterizer::new();
        for (seconds, delta, scale, pixel) in [
            (0.0, 0.0, 1.0, [0, 0, 64, 255]),
            (0.5, 0.25, 2.0, [128, 64, 128, 255]),
            (0.25, 0.5, 1.0, [64, 128, 64, 255]),
        ] {
            let mut options = PrepareOptions::new(Extent {
                width: 8.0,
                height: 8.0,
            });
            options.frame_time = FrameTime { seconds, delta };
            options
                .stylesheets
                .push(".paint{width:8px;height:8px;--zgui-shader:clock}".into());
            let mut root = StaticNode::new("root", Tag::Box);
            root.classes.push("paint".into());
            let mut layout = PreparedLayout::prepare(root, options, &resources).unwrap();
            let image = gpu
                .rasterize_at_scale(&mut layout, "root", scale, RasterOptions::default())
                .unwrap();
            let RasterPixels::PremultipliedRgba(bytes) = image.pixels else {
                panic!("expected raw pixels")
            };
            assert_eq!(bytes[..4], pixel);
        }
    }

    #[test]
    fn wgsl_is_parsed_and_validated_before_registration() {
        let syntax = "fn shade(input: ShaderInput, params: Params) -> vec4<f32> { return ; } ?";
        let invalid = "fn shade(input: ShaderInput, params: Params) -> vec4<f32> { return; }";
        for (snippet, diagnostic) in [(syntax, "could not parse WGSL"), (invalid, "invalid WGSL")] {
            let error =
                compile(ShaderMode::Paint, snippet).expect_err("invalid shader must not register");
            assert!(error.contains(diagnostic), "{error}");
        }
    }

    #[test]
    fn wgsl_cannot_extend_the_renderer_pipeline_interface() {
        let extra_binding = format!("@group(3) @binding(0) var<uniform> extra: f32;\n{PAINT}");
        let extra_stage = format!("@compute @workgroup_size(1) fn extra() {{}}\n{PAINT}");
        for (snippet, diagnostic) in [
            (&extra_binding, "resource bindings"),
            (&extra_stage, "cannot add shader stages"),
        ] {
            let error = compile(ShaderMode::Paint, snippet)
                .expect_err("extensions cannot match the renderer pipeline");
            assert!(error.contains(diagnostic), "{error}");
        }
        assert!(
            compile(ShaderMode::Coverage, PAINT).is_err(),
            "a paint function cannot be used as coverage"
        );
    }

    #[test]
    fn f32_parameter_reflection_preserves_layout_padding() {
        let snippet = "
            struct /* reflected even with a comment */ Params { first: f32, @align(16) last: f32 }
            fn shade(input: ShaderInput, params: Params) -> vec4<f32> {
                return vec4<f32>(params.first, params.last, 0.0, 1.0);
            }
        ";
        let compiled = compile(ShaderMode::Paint, snippet).expect("padded scalar parameters fit");
        assert_eq!(
            compiled.params.fields,
            [(String::from("first"), 0), (String::from("last"), 16)]
        );
    }

    #[test]
    fn reject_parameters_that_css_cannot_write_or_that_overflow_the_uniform() {
        let integer = format!("struct Params {{ amount: u32 }}\n{PAINT}");
        let oversized = format!("struct Params {{ @size(68) amount: f32 }}\n{PAINT}");
        let error =
            compile(ShaderMode::Paint, &integer).expect_err("a CSS float cannot be sent to u32");
        assert!(
            error.contains("`Params.amount` must be an `f32` scalar"),
            "{error}"
        );
        assert!(
            compile(ShaderMode::Paint, &oversized).is_err(),
            "parameters cannot overrun their uniform block"
        );
    }

    #[test]
    fn manifest_rejects_duplicate_reserved_and_unreachable_names() {
        let path = Path::new("shaders.json");
        let duplicates = r#"[
            {"name":"glow","mode":"paint","path":"a.wgsl"},
            {"name":"glow","mode":"filter","path":"b.wgsl"}
        ]"#;
        let error = manifest_entries(path, duplicates)
            .expect_err("effect names must be unique across modes");
        assert!(
            error.to_string().contains("duplicate effect name"),
            "{error}"
        );
        for name in ["NoNe", "inherit", "12glow", "two words"] {
            let invalid = format!(r#"[{{"name":"{name}","mode":"paint","path":"a.wgsl"}}]"#);
            let error = manifest_entries(path, &invalid)
                .expect_err("effect name must be selectable from CSS");
            assert!(error.to_string().contains(name), "{error}");
        }
    }

    #[test]
    fn reach_is_an_optional_nonnegative_filter_only_distance() {
        for (mode, reach, diagnostic) in [
            ("filter", "-1", "reach must be"),
            ("filter", "1e39", "reach must be"),
            ("filter", "null", "invalid type"),
            ("paint", "0", "reach is only allowed"),
            ("coverage", "1", "reach is only allowed"),
        ] {
            let invalid = format!(
                r#"[{{"name":"test-effect","mode":"{mode}","path":"a.wgsl","reach":{reach}}}]"#
            );
            let error = manifest_entries(Path::new("shaders.json"), &invalid)
                .expect_err("invalid reach must not register");
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
    }
}
