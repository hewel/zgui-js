use std::{
    env,
    error::Error,
    fs,
    io::{self, Read},
    path::Path,
};

use ibex_aot::{
    EmitOptions, auto_select_manifest, emit_c_module_with_options, fnv1a64, load_pgo_feedback,
};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let index: usize = args.next().ok_or("missing module index")?.parse()?;
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes)?;
    let view = ibex_bc::verify_module_header(&bytes).map_err(|e| e.to_string())?;
    let prefix = format!("zgui_m{index}");
    let mode = args.next();
    let feedback = args
        .next()
        .map(|path| load_pgo_feedback(Path::new(&path)))
        .transpose()?;
    let count = view.header.num_functions;
    if let Some(fb) = &feedback {
        if fb.module_hash == 0 || fb.module_hash != fnv1a64(&bytes) || fb.verified_fns.is_empty() {
            return Err("missing or mismatched feedback".into());
        }
        if fb.verified_fns.iter().any(|&id| id >= count)
            || fb
                .mono_calls
                .iter()
                .any(|(&(id, _), &(to, _))| id >= count || to >= count)
        {
            return Err("out-of-range PGO function".into());
        }
    }
    let compile_mask = match mode.as_deref() {
        Some("full") => None,
        Some("auto") => {
            let manifest = auto_select_manifest(&bytes)?;
            let mut mask = vec![false; count as usize];
            for key in manifest.weights.keys() {
                let id: usize = key
                    .strip_prefix("fn#")
                    .ok_or("invalid auto selector")?
                    .parse()?;
                *mask.get_mut(id).ok_or("invalid auto function ID")? = true;
            }
            eprintln!(
                "{prefix}: auto selected {} functions",
                manifest.weights.len()
            );
            Some(mask)
        }
        Some("hot") => {
            let fb = feedback.as_ref().ok_or("hot selection requires PGO")?;
            let mut ranked: Vec<_> = fb.hot_callees().into_iter().collect();
            if ranked.is_empty() {
                return Err("no observed callee targets".into());
            }
            // Match the function-count cap of auto_select_manifest, but rank by
            // sampled same-module calls instead of static loop density.
            ranked.sort_unstable_by_key(|&(id, hits)| (std::cmp::Reverse(hits), id));
            let mut mask = vec![false; count as usize];
            for (id, _) in ranked.into_iter().take(48) {
                mask[id as usize] = true;
            }
            Some(mask)
        }
        _ => return Err("expected full, auto or hot".into()),
    };
    let pgo_feedback = if let Some(fb) = feedback {
        let selected = |id: u32| compile_mask.as_ref().is_none_or(|mask| mask[id as usize]);
        eprintln!(
            "{prefix}: PGO {}/{} observed functions, {}/{} IC sites, {}/{} monomorphic edges in selection",
            fb.verified_fns.iter().filter(|&&id| selected(id)).count(),
            fb.verified_fns.len(),
            fb.ic_kinds.keys().filter(|(id, _)| selected(*id)).count(),
            fb.ic_kinds.len(),
            fb.mono_calls
                .iter()
                .filter(|((id, _), (to, _))| selected(*id) && selected(*to))
                .count(),
            fb.mono_calls.len(),
        );
        Some(fb.into())
    } else {
        None
    };
    let source = emit_c_module_with_options(
        &bytes,
        &EmitOptions {
            emit_main: false,
            symbol_prefix: prefix.clone(),
            compile_mask,
            pgo_feedback,
            ..EmitOptions::default()
        },
    )?;
    fs::write(format!("{prefix}.c"), source)?;
    println!("{}", view.header.num_functions);
    Ok(())
}
