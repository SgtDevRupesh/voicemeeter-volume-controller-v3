//! Draws the app icon (three mixer faders) and embeds it with the manifest.
use std::{env, fs, path::PathBuf};

const SIZES: [usize; 7] = [16, 20, 24, 32, 48, 64, 256];

fn rounded(x: f32, y: f32, [x0, y0, x1, y1]: [f32; 4], r: f32) -> bool {
    let (dx, dy) = (x - x.clamp(x0 + r, x1 - r), y - y.clamp(y0 + r, y1 - r));
    dx * dx + dy * dy <= r * r
}

/// Colour (BGRA) of a point on a 32x32 canvas.
fn sample(x: f32, y: f32) -> [u8; 4] {
    for (cx, ky) in [(8.0, 20.0), (16.0, 9.0), (24.0, 15.0)] {
        if rounded(x, y, [cx - 3.5, ky - 2.5, cx + 3.5, ky + 2.5], 1.5) {
            return [176, 224, 64, 255];
        }
        if rounded(x, y, [cx - 1.0, 5.0, cx + 1.0, 27.0], 1.0) {
            return [125, 100, 90, 255];
        }
    }
    if rounded(x, y, [0.0, 0.0, 32.0, 32.0], 7.0) { [44, 32, 28, 255] } else { [0; 4] }
}

/// One 32-bit DIB as an .ico stores it: header, bottom-up pixels, empty AND mask.
fn image(n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for v in [40, n as u32, 2 * n as u32, 1 | (32 << 16), 0, 0, 0, 0, 0, 0] {
        out.extend(v.to_le_bytes());
    }
    for py in (0..n).rev() {
        for px in 0..n {
            let mut sum = [0u32; 4];
            for i in 0..16 {
                let at = |p: usize, s: usize| (p as f32 + (s as f32 + 0.5) / 4.0) * 32.0 / n as f32;
                let c = sample(at(px, i % 4), at(py, i / 4));
                for k in 0..3 {
                    sum[k] += c[k] as u32 * c[3] as u32;
                }
                sum[3] += c[3] as u32;
            }
            let colour = |k: usize| sum[k].checked_div(sum[3]).unwrap_or(0) as u8;
            out.extend([colour(0), colour(1), colour(2), (sum[3] / 16) as u8]);
        }
    }
    out.extend(vec![0; n.div_ceil(32) * 4 * n]);
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    let images: Vec<_> = SIZES.iter().map(|&n| image(n)).collect();
    let mut ico = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut offset = 6 + 16 * SIZES.len();
    for (&n, data) in SIZES.iter().zip(&images) {
        ico.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]); // 256 wraps to 0, as the format wants
        ico.extend((data.len() as u32).to_le_bytes());
        ico.extend((offset as u32).to_le_bytes());
        offset += data.len();
    }
    ico.extend(images.concat());
    fs::write(out.join("vvc.ico"), ico).unwrap();

    let manifest = fs::canonicalize("assets/app.manifest").unwrap();
    let manifest = manifest.to_str().unwrap().trim_start_matches(r"\\?\").replace('\\', "/");
    fs::write(out.join("app.rc"), format!("1 ICON \"vvc.ico\"\n1 24 \"{manifest}\"\n")).unwrap();
    embed_resource::compile(out.join("app.rc"), embed_resource::NONE).manifest_required().unwrap();
}
