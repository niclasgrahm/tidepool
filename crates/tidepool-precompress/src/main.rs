//! Compresses the built UI once, when it is built, so the server never has to.
//!
//! trunk runs this after a release build (`[[hooks]]` in
//! `frontend/Trunk.toml`), before it moves the build into `frontend/dist`.
//! Every asset that compresses gets a `.br` and a `.gz` beside it, which
//! `tidepool_server::ui` serves to clients that accept them. Debug builds
//! (`just dev`) are left alone: they are rebuilt all the time and never
//! leave the machine.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// What is worth compressing. Images and fonts already are.
const EXTENSIONS: [&str; 7] = ["css", "js", "json", "map", "mjs", "svg", "wasm"];

fn main() -> Result<()> {
    let from_trunk = std::env::var_os("TRUNK_STAGING_DIR");
    if from_trunk.is_some() && std::env::var("TRUNK_PROFILE").as_deref() == Ok("debug") {
        return Ok(());
    }
    let dir = std::env::args_os()
        .nth(1)
        .or(from_trunk)
        .map(PathBuf::from)
        .context("which directory? Pass one, or run this as a trunk hook")?;
    compress_dir(&dir.join("assets"))
}

/// Compress every file directly in `dir` that is worth it.
fn compress_dir(dir: &Path) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        let worth_it = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| EXTENSIONS.contains(&e));
        if !worth_it {
            continue;
        }
        let raw = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let variants = [("br", brotli(&raw)?), ("gz", gzip(&raw)?)];
        for (extension, packed) in variants {
            // a variant that isn't smaller would only cost space
            if packed.len() < raw.len() {
                let mut name = path.clone().into_os_string();
                name.push(".");
                name.push(extension);
                std::fs::write(&name, &packed)
                    .with_context(|| format!("writing {}", Path::new(&name).display()))?;
            }
        }
    }
    Ok(())
}

fn brotli(raw: &[u8]) -> Result<Vec<u8>> {
    let params = brotli::enc::BrotliEncoderParams {
        quality: 11,
        lgwin: 22,
        size_hint: raw.len(),
        ..Default::default()
    };
    let mut out = Vec::new();
    brotli::BrotliCompress(&mut &raw[..], &mut out, &params)?;
    Ok(out)
}

fn gzip(raw: &[u8]) -> Result<Vec<u8>> {
    // no file name or time in the header: the same input, the same bytes
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(raw)?;
    Ok(encoder.finish()?)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn assets_get_variants_that_unpack_to_themselves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let text = "body { color: teal }\n".repeat(200);
        std::fs::write(dir.path().join("style-1.css"), &text)?;
        // already compressed, and too small to gain anything
        std::fs::write(dir.path().join("logo-1.png"), &text)?;
        std::fs::write(dir.path().join("tiny-1.js"), "x")?;
        compress_dir(dir.path())?;

        let mut names: Vec<String> = std::fs::read_dir(dir.path())?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?;
        names.sort();
        assert_eq!(
            names,
            [
                "logo-1.png",
                "style-1.css",
                "style-1.css.br",
                "style-1.css.gz",
                "tiny-1.js"
            ]
        );
        let mut unpacked = String::new();
        let gz = std::fs::File::open(dir.path().join("style-1.css.gz"))?;
        flate2::read::GzDecoder::new(gz).read_to_string(&mut unpacked)?;
        assert_eq!(unpacked, text);
        let mut unpacked = Vec::new();
        let br = std::fs::read(dir.path().join("style-1.css.br"))?;
        brotli::BrotliDecompress(&mut &br[..], &mut unpacked)?;
        assert_eq!(unpacked, text.as_bytes());

        // again over its own output: variants aren't compressed themselves
        compress_dir(dir.path())?;
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 5);
        Ok(())
    }
}
