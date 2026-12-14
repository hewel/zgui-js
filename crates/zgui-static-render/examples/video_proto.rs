//! Phase 0: seekable native motion graphics. Run from the workspace root:
//! cargo run --release -p zgui-static-render --example video_proto -- --verify-determinism
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use zgui_static_render::{
    Extent, FrameTime, PrepareOptions, PreparedLayout, RasterBackground, RasterFormat,
    RasterOptions, Rasterizer, Rect, ResourceConfig, ResourceSet, StaticNode, Tag, TextAa,
};

type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

struct Movie {
    width: u32,
    height: u32,
    fps: u32,
    duration_frames: u32,
}

struct Args {
    movie: Movie,
    out: PathBuf,
    stills: Vec<(u32, PathBuf)>,
    still_only: bool,
    verify: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut movie = Movie {
            width: 1920,
            height: 1080,
            fps: 30,
            duration_frames: 180,
        };
        let mut out = PathBuf::from("target/video-proto/demo.mp4");
        let mut stills = Vec::new();
        let mut still_only = false;
        let mut verify = false;
        let mut args = env::args().skip(1);
        while let Some(flag) = args.next() {
            let mut next = || {
                args.next()
                    .ok_or_else(|| format!("missing value for {flag}"))
            };
            match flag.as_str() {
                "--width" => movie.width = next()?.parse()?,
                "--height" => movie.height = next()?.parse()?,
                "--fps" => movie.fps = next()?.parse()?,
                "--frames" => movie.duration_frames = next()?.parse()?,
                "--out" => out = next()?.into(),
                "--still" => stills.push((next()?.parse()?, PathBuf::from(next()?))),
                "--still-only" => still_only = true,
                "--verify-determinism" => verify = true,
                _ => return Err(format!("unknown option: {flag}").into()),
            }
        }
        if [movie.width, movie.height, movie.fps, movie.duration_frames].contains(&0) {
            return Err("dimensions, fps and frame count must be positive".into());
        }
        if !still_only && (!movie.width.is_multiple_of(2) || !movie.height.is_multiple_of(2)) {
            return Err("yuv420p requires even width and height".into());
        }
        if still_only && stills.is_empty() {
            return Err("--still-only requires --still INDEX PATH".into());
        }
        for (index, path) in &stills {
            if *index >= movie.duration_frames {
                return Err(format!("frame {index} outside the movie").into());
            }
            if !still_only && *path == out {
                return Err("still and movie paths must differ".into());
            }
        }
        Ok(Self {
            movie,
            out,
            stills,
            still_only,
            verify,
        })
    }
}

fn ease_out_cubic(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

fn ease_in_out_cubic(t: f64) -> f64 {
    if t < 0.5 {
        4.0 * t.powi(3)
    } else {
        1.0 - 4.0 * (1.0 - t).powi(3)
    }
}

fn interpolate(
    frame: u32,
    [start, end]: [u32; 2],
    [a, b]: [f64; 2],
    easing: fn(f64) -> f64,
) -> f64 {
    let t = f64::from(frame.saturating_sub(start)) / f64::from((end - start).max(1));
    a + (b - a) * easing(t.min(1.0))
}

// Unit-mass underdamped step response, starting at rest. No integration history.
fn spring(frame: u32, fps: u32, stiffness: f64, damping: f64) -> f64 {
    let t = f64::from(frame) / f64::from(fps);
    let decay = damping / 2.0;
    let omega = (stiffness - decay * decay).sqrt();
    let (sin, cos) = (omega * t).sin_cos();
    1.0 - (-decay * t).exp() * (cos + decay / omega * sin)
}

#[derive(Clone, Copy)]
struct Sequence {
    frame: u32,
    fps: u32,
}

impl Sequence {
    fn at(self, seconds: f64) -> u32 {
        (seconds * f64::from(self.fps)).round() as u32
    }

    fn after(self, seconds: f64) -> Self {
        Self {
            frame: self.frame.saturating_sub(self.at(seconds)),
            ..self
        }
    }

    fn fade(self, start: f64, end: f64) -> f64 {
        interpolate(
            self.frame,
            [self.at(start), self.at(end)],
            [0.0, 1.0],
            ease_in_out_cubic,
        )
    }

    fn rise(self) -> f64 {
        1.0 - spring(self.frame, self.fps, 205.0, 19.0)
    }
}

const CSS: &str = r#"
    * { box-sizing: border-box; }
    .canvas { position:relative; width:100vw; height:100vh; overflow:hidden;
        background:linear-gradient(120deg,#141c30,#090e19 65%,#110f18); }
    .light { position:absolute; width:100%; height:100%;
        background:radial-gradient(ellipse at 78% 45%,#39467788,#10162800 60%); }
    .stage { position:absolute; width:1920px; height:1080px; }
    text { display:block; position:absolute; white-space:nowrap; font-family:'Noto Sans','Noto Sans CJK SC';
        line-height:1.4; color:#f4f6ff; }
    vector, .layer, .bar, .pulse { position:absolute; }
    .layer { width:1920px; height:1080px; }
    .badge { font-size:24px; color:#ffbb87; background:#ff955014; border:1px solid #ffad7066;
        padding:10px 25px; border-radius:40px; }
    .title { font-size:101px; font-weight:700; letter-spacing:-3px; }
    .sub { font-size:37px; color:#bfcbe1; }
    .heading { font-size:74px; font-weight:700; }
    .note { font-size:25px; color:#b1c1dd; }
    .rail { position:absolute; display:flex; flex-direction:row; align-items:flex-start;
        justify-content:space-between; width:1680px; height:420px; }
    .card { position:relative; width:346px; height:292px; border-radius:22px;
        background:linear-gradient(145deg,#293550,#151e31); border:2px solid #465671;
        box-shadow:0 18px 34px #03061066; }
    .lit { border-color:#ffa460; background:linear-gradient(145deg,#463439,#201e2c); }
    .name { font-size:33px; font-weight:700; }
    .number { font-size:24px; color:#ffb274; }
    .hud { font-size:23px; color:#c5cfe3; font-variant-numeric:tabular-nums; }
    .bar { height:5px; background:#34405a; }
    .fill { background:#ffa15c; }
    .pulse { width:16px; height:16px; border-radius:8px; background:#fff3ce;
        box-shadow:0 0 18px 6px #ff8b3c; }
    .veil { background:#090e19; }
"#;

fn node(key: impl Into<String>, tag: Tag, class: &str) -> StaticNode {
    let mut n = StaticNode::new(key, tag);
    n.classes.push(class.into());
    n
}

fn style(n: &mut StaticNode, name: &str, value: impl Into<String>) {
    n.style.push((name.into(), value.into()));
}

fn place(n: &mut StaticNode, x: f64, y: f64) {
    style(n, "left", format!("{x}px"));
    style(n, "top", format!("{y}px"));
}

fn opacity(n: &mut StaticNode, alpha: f64) {
    style(n, "opacity", format!("{alpha:.4}"));
}

fn label(
    key: impl Into<String>,
    class: &str,
    text: impl Into<String>,
    x: f64,
    y: f64,
) -> StaticNode {
    let mut n = node(key, Tag::Text, class);
    n.text = Some(text.into());
    place(&mut n, x, y);
    n
}

fn drawing(key: impl Into<String>, size: u32, body: &str, x: f64, y: f64) -> StaticNode {
    let mut n = node(key, Tag::Vector, "art");
    place(&mut n, x, y);
    style(&mut n, "width", format!("{size}px"));
    style(&mut n, "height", format!("{size}px"));
    n.svg = Some(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 {size} {size}">{body}</svg>"#
    ));
    n
}

// A stack of exposure frames fans open, then closes around the selected still.
fn exposures(time: Sequence, closing: bool) -> StaticNode {
    use std::fmt::Write;
    let mut svg = String::new();
    let spread = if closing {
        0.25 + 0.75 * time.rise()
    } else {
        1.0 - time.rise()
    };
    for i in (0..12).rev() {
        let depth = f64::from(i) / 11.0;
        let angle = -34.0 * spread * depth;
        let x = 48.0 + 174.0 * spread * depth;
        let y = 245.0 - 120.0 * spread * depth;
        let color = if i == 0 { "#ffa05a" } else { "#93baff" };
        let alpha = 1.0 - depth * 0.82;
        write!(svg, r##"<rect x="{x}" y="{y}" width="392" height="248" rx="24" transform="rotate({angle} {} {})" fill="#161e33" fill-opacity="0.64" stroke="{color}" stroke-opacity="{alpha}" stroke-width="3"/>"##, x + 196.0, y + 124.0).expect("writing to String");
    }
    svg.push_str(r##"<path d="M216 312 L306 369 L216 426 Z" fill="#ffa05a"/>"##);
    drawing("exposures", 700, &svg, 1110.0, 164.0)
}

fn headline(time: Sequence, closing: bool) -> StaticNode {
    let mut group = node("headline", Tag::Box, "layer");
    let (title, sub) = if closing {
        ("每一帧，都能重现。", "指定帧号，直接渲染封面或整段视频。")
    } else {
        ("zgui-static-render", "用 Rust 把界面渲染成视频。")
    };
    let mut subtitle = label(
        "subtitle",
        "sub",
        sub,
        124.0,
        607.0 + 52.0 * time.after(0.16).rise(),
    );
    opacity(&mut subtitle, time.fade(0.16, 0.48));
    group.children.extend([
        label("phase", "badge", "PHASE 0 · 原生代码视频原型", 124.0, 344.0),
        label("title", "title", title, 120.0, 436.0 + 85.0 * time.rise()),
        subtitle,
        exposures(time, closing),
    ]);
    opacity(
        &mut group,
        time.fade(0.0, 0.23)
            * if closing {
                1.0
            } else {
                1.0 - time.fade(1.68, 2.0)
            },
    );
    group
}

const STAGES: [(&str, &str, &str); 4] = [
    (
        "StaticNode",
        "构建节点树",
        "M25 5 H47 V23 H25 Z M36 23 V37 M14 49 V37 H58 V49 M5 49 H23 V67 H5 Z M49 49 H67 V67 H49 Z",
    ),
    (
        "Stylo + Cephal",
        "计算样式与布局",
        "M5 8 H67 V64 H5 Z M5 26 H67 M29 26 V64",
    ),
    (
        "Parley + Vello",
        "排版与绘制",
        "M6 60 L25 10 H30 L49 60 M13 43 H42 M54 11 H67 M60 11 V60 M54 60 H67",
    ),
    (
        "wgpu → FFmpeg",
        "输出视频",
        "M5 11 H67 V61 H5 Z M29 25 L47 36 L29 47 Z",
    ),
];

fn pipeline(t: Sequence) -> StaticNode {
    let mut rail = node("rail", Tag::Row, "rail");
    place(&mut rail, 120.0, 397.0);
    for (i, (name, caption, icon)) in STAGES.iter().enumerate() {
        let local = t.after(i as f64 * 0.13);
        let mut card = node(*name, Tag::Box, "card");
        let lift = 106.0 * local.rise();
        style(&mut card, "margin-top", format!("{lift}px"));
        opacity(&mut card, local.fade(0.0, 0.22));
        if t.frame >= t.at(0.2 + i as f64 * 0.68) && t.frame < t.at(0.88 + i as f64 * 0.68) {
            card.classes.push("lit".into());
        }
        let body = format!(
            r##"<path d="{icon}" stroke="#ffae70" stroke-width="4" stroke-linejoin="round" stroke-linecap="round" fill="none"/>"##
        );
        card.children.extend([
            drawing(format!("icon{i}"), 72, &body, 28.0, 32.0),
            label(
                format!("number{i}"),
                "number",
                format!("0{}", i + 1),
                282.0,
                30.0,
            ),
            label(format!("name{i}"), "name", *name, 28.0, 142.0),
            label(format!("caption{i}"), "note", *caption, 29.0, 207.0),
        ]);
        rail.children.push(card);
    }
    rail
}

fn connect(group: &mut StaticNode, t: Sequence, i: usize, a: Rect, b: Rect) {
    let start = 0.2 + 0.68 * i as f64;
    let progress = t.fade(start, start + 0.68);
    let x = a.x + a.width;
    let y = a.y + a.height / 2.0;
    let dx = b.x - x;
    let dy = b.y + b.height / 2.0 - y;
    // Path-only vectors fill with currentColor. Keep the view box tight around the ribbon.
    let top = dy.min(0.0) - 2.0;
    let height = dy.abs() + 4.0;
    for (kind, fraction, color) in [("track", 1.0, "#63718c"), ("trace", progress, "#ff9e56")] {
        if fraction == 0.0 {
            continue;
        }
        let mut line = node(format!("{kind}{i}"), Tag::Vector, "link");
        place(&mut line, x, y + top);
        style(&mut line, "width", format!("{dx}px"));
        style(&mut line, "height", format!("{height}px"));
        style(&mut line, "color", color);
        line.view_box = Some(format!("0 {top} {dx} {height}"));
        line.d = Some(format!(
            "M0 -2 l{} {} v4 L0 2 Z",
            dx * fraction,
            dy * fraction
        ));
        opacity(&mut line, t.after((i + 1) as f64 * 0.13).fade(0.0, 0.22));
        group.children.push(line);
    }
    if progress > 0.0 && progress < 1.0 {
        let mut dot = node("pulse", Tag::Box, "pulse");
        place(&mut dot, x + dx * progress - 8.0, y + dy * progress - 8.0);
        group.children.push(dot);
    }
}

impl Movie {
    fn hud(&self, stage: &mut StaticNode, frame: u32) {
        let seconds = frame / self.fps;
        let code = format!(
            "{:02}:{:02}:{:02}  ·  FRAME {frame:03} / {:03}",
            seconds / 60,
            seconds % 60,
            frame % self.fps,
            self.duration_frames
        );
        let spec = format!("{} × {}  /  {} FPS", self.width, self.height, self.fps);
        let mut track = node("track", Tag::Box, "bar");
        place(&mut track, 120.0, 978.0);
        style(&mut track, "width", "1680px");
        let mut fill = node("progress", Tag::Box, "bar");
        fill.classes.push("fill".into());
        let width = 1680.0 * f64::from(frame + 1) / f64::from(self.duration_frames);
        style(&mut fill, "width", format!("{width}px"));
        track.children.push(fill);
        let mut format = label("format", "hud", spec, 0.0, 918.0);
        style(&mut format, "left", "auto");
        style(&mut format, "right", "120px");
        stage
            .children
            .extend([label("timecode", "hud", code, 120.0, 918.0), format, track]);
    }

    fn layout(
        &self,
        resources: &ResourceSet,
        frame: u32,
        stats: &mut Stats,
    ) -> Result<PreparedLayout> {
        let time = Sequence {
            frame,
            fps: self.fps,
        };
        let scale = (f64::from(self.width) / 1920.0).min(f64::from(self.height) / 1080.0);
        let viewport = Extent {
            width: f64::from(self.width) / scale,
            height: f64::from(self.height) / scale,
        };
        let mut options = PrepareOptions::new(viewport);
        options.scale = scale;
        options.frame_time = FrameTime {
            seconds: f64::from(frame) / f64::from(self.fps),
            delta: 1.0 / f64::from(self.fps),
        };
        options.text_aa = TextAa::Grayscale;
        options.stylesheets.push(CSS.into());
        let mut root = node("canvas", Tag::Box, "canvas");
        root.children.push(node("light", Tag::Box, "light"));
        let mut stage = node("stage", Tag::Box, "stage");
        place(
            &mut stage,
            (viewport.width - 1920.0) / 2.0,
            (viewport.height - 1080.0) / 2.0,
        );
        if frame < time.at(2.0) {
            stage.children.push(headline(time, false));
        } else if frame < time.at(4.5) {
            let t = time.after(2.0);
            let mut group = node("pipeline", Tag::Box, "layer");
            opacity(&mut group, 1.0 - t.fade(2.25, 2.5));
            group.children.push(pipeline(t));
            // Measure just the rail in the same 1920 × 1080 containing block. The
            // second pass adds only absolute siblings, so it cannot reflow the cards.
            let mut probe = PrepareOptions::new(Extent {
                width: 1920.0,
                height: 1080.0,
            });
            probe.scale = scale;
            probe.frame_time = options.frame_time;
            probe.stylesheets.push(CSS.into());
            let start = Instant::now();
            let measured = PreparedLayout::prepare(group.clone(), probe, resources)?;
            stats.pass1 += start.elapsed();
            let bounds = |name| {
                measured
                    .metrics(name)
                    .map(|m| m.border_box)
                    .ok_or("missing pipeline card")
            };
            for (i, pair) in STAGES.windows(2).enumerate() {
                connect(&mut group, t, i, bounds(pair[0].0)?, bounds(pair[1].0)?);
            }
            let offset = interpolate(t.frame, [0, t.at(0.35)], [42.0, 0.0], ease_out_cubic);
            group.children.push(label(
                "heading",
                "heading",
                "从节点到视频",
                120.0,
                183.0 + offset,
            ));
            stage.children.push(group);
        } else {
            stage.children.push(headline(time.after(4.5), true));
        }
        self.hud(&mut stage, frame);
        root.children.push(stage);
        let fade = time.fade(5.6, 6.0);
        if fade > 0.0 {
            let mut veil = node("veil", Tag::Box, "veil");
            style(&mut veil, "position", "absolute");
            style(&mut veil, "inset", "0");
            opacity(&mut veil, fade);
            root.children.push(veil);
        }
        let start = Instant::now();
        let layout = PreparedLayout::prepare(root, options, resources)?;
        stats.pass2 += start.elapsed();
        Ok(layout)
    }
}

#[derive(Default)]
struct Stats {
    pass1: Duration,
    pass2: Duration,
    raster: Duration,
    write: Duration,
}

impl Stats {
    fn report(&self, frames: u32, wall: Duration, bytes: u64) {
        let seconds = wall.as_secs_f64();
        let count = f64::from(frames);
        for (name, elapsed) in [
            ("pass1_prepare", self.pass1),
            ("pass2_prepare", self.pass2),
            ("rasterize", self.raster),
            ("ffmpeg_write", self.write),
        ] {
            let s = elapsed.as_secs_f64();
            println!(
                "{name:14} {:8.3} ms/frame  {:5.1}% of wall",
                s * 1000.0 / count,
                100.0 * s / seconds
            );
        }
        println!(
            "{frames} frames in {seconds:.3}s, {:.2} fps, {bytes} bytes",
            count / seconds
        );
        if let Ok(status) = fs::read_to_string("/proc/self/status")
            && let Some(peak) = status.lines().find(|s| s.starts_with("VmHWM:"))
        {
            println!("{peak}");
        }
    }
}

struct Renderer {
    movie: Movie,
    resources: ResourceSet,
    gpu: Rasterizer,
}

impl Renderer {
    fn render(
        &mut self,
        frame: u32,
        format: RasterFormat,
        stats: &mut Stats,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let mut layout = self.movie.layout(&self.resources, frame, stats)?;
        let start = Instant::now();
        let image = self.gpu.rasterize_into(
            &mut layout,
            "canvas",
            RasterOptions {
                background: RasterBackground::Opaque,
                format,
                crop: None,
            },
            out,
        )?;
        stats.raster += start.elapsed();
        if (image.pixel_width, image.pixel_height) != (self.movie.width, self.movie.height) {
            return Err(format!(
                "unexpected raster size {}x{}",
                image.pixel_width, image.pixel_height
            )
            .into());
        }
        Ok(())
    }

    fn verify(&mut self) -> Result<()> {
        let last = self.movie.duration_frames - 1;
        let mid = self.movie.duration_frames / 2;
        let mut seek = |from| -> Result<_> {
            let mut stats = Stats::default();
            let mut bytes = Vec::new();
            self.render(
                from,
                RasterFormat::PremultipliedRgba,
                &mut stats,
                &mut bytes,
            )?;
            self.render(mid, RasterFormat::PremultipliedRgba, &mut stats, &mut bytes)?;
            Ok(bytes)
        };
        let forward = seek(0)?;
        let backward = seek(last)?;
        let hash = Sha256::digest(&forward);
        if hash != Sha256::digest(&backward) || forward != backward {
            return Err(format!("frame {mid} changed after seeking").into());
        }
        println!(
            "frame {mid}: identical RGBA after 0 → {mid} and {last} → {mid}, SHA-256 {hash:x}"
        );
        Ok(())
    }

    fn encode(&mut self, out: &Path) -> Result<()> {
        create_parent(out)?;
        let Movie {
            width,
            height,
            fps,
            duration_frames,
        } = self.movie;
        let start = Instant::now();
        let mut encoder = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pixel_format",
                "rgba",
                "-video_size",
            ])
            .arg(format!("{width}x{height}"))
            .arg("-framerate")
            .arg(fps.to_string())
            .args([
                "-i",
                "pipe:0",
                "-vf",
                "scale=out_color_matrix=bt709:out_range=tv",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-crf",
                "18",
                "-preset",
                "fast",
                "-movflags",
                "+faststart",
            ])
            .arg(out)
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stats = Stats::default();
        let written = (|| -> Result<()> {
            let mut pipe = encoder.stdin.take().ok_or("missing ffmpeg stdin")?;
            let mut rgba = Vec::new();
            for frame in 0..duration_frames {
                self.render(
                    frame,
                    RasterFormat::PremultipliedRgba,
                    &mut stats,
                    &mut rgba,
                )?;
                let before = Instant::now();
                pipe.write_all(&rgba)?;
                stats.write += before.elapsed();
            }
            Ok(())
        })();
        // Close stdin and reap the child even if rendering or writing failed.
        let status = encoder.wait()?;
        written?;
        if !status.success() {
            return Err(format!("ffmpeg exited with {status}").into());
        }
        stats.report(duration_frames, start.elapsed(), fs::metadata(out)?.len());
        Ok(())
    }
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse()?;
    let mut renderer = Renderer {
        movie: args.movie,
        resources: ResourceSet::load(ResourceConfig::default())?,
        gpu: Rasterizer::new(),
    };
    if args.verify {
        renderer.verify()?;
    }
    let mut png = Vec::new();
    for (frame, path) in args.stills {
        create_parent(&path)?;
        renderer.render(frame, RasterFormat::Png, &mut Stats::default(), &mut png)?;
        fs::write(path, &png)?;
    }
    drop(png);
    if !args.still_only {
        renderer.encode(&args.out)?;
    }
    Ok(())
}
