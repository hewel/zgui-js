mod shaders;

use std::{env, io, os::unix::net::UnixStream, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let mut control = None;
    let mut raster_socket = None;
    let mut raster_token = None;
    let mut shader_manifest = None;
    while let Some(flag) = args.next() {
        let slot = match flag.to_str() {
            Some("--control-socket") => &mut control,
            Some("--raster-socket") => &mut raster_socket,
            Some("--raster-token") => &mut raster_token,
            Some("--shader-manifest") => &mut shader_manifest,
            Some("--help" | "-h") => {
                println!(
                    "Usage: zgui-static-render --control-socket PATH [--raster-socket PATH] [--raster-token HEX] [--shader-manifest PATH]"
                );
                return Ok(());
            }
            _ => return Err(io::Error::other(format!("unknown argument {flag:?}")).into()),
        };
        if slot.is_some() {
            return Err(io::Error::other(format!("duplicate argument {flag:?}")).into());
        }
        *slot = Some(
            args.next()
                .ok_or_else(|| io::Error::other(format!("missing value for {flag:?}")))?,
        );
    }
    let path = PathBuf::from(
        control.ok_or_else(|| io::Error::other("--control-socket PATH is required"))?,
    );
    let token = raster_token
        .map(|value| {
            value.into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "--raster-token must be hexadecimal")
            })
        })
        .transpose()?;
    if let Some(manifest) = shader_manifest {
        shaders::load(std::path::Path::new(&manifest))?;
    }
    if let Some(raster_socket) = raster_socket {
        zgui_static_render::serve_with_raster_socket(&path, &PathBuf::from(raster_socket), token)?;
    } else {
        if token.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--raster-token requires --raster-socket",
            )
            .into());
        }
        zgui_static_render::serve(UnixStream::connect(path)?)?;
    }
    Ok(())
}
