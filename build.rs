//! Compiles the GLSL shaders in `shaders/` to SPIR-V with `glslc` at build time.
//! If `glslc` is unavailable, falls back to the committed binaries in `shaders/prebuilt/`.
//! The renderer includes them with `include_bytes!(concat!(env!("OUT_DIR"), "/<name>.spv"))`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SHADERS: &[&str] = &["quad.vert", "texture.frag", "solid.frag"];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let shader_dir = manifest_dir.join("shaders");
    let prebuilt_dir = shader_dir.join("prebuilt");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GLSLC");
    let glslc = env::var("GLSLC").unwrap_or_else(|_| "glslc".to_string());
    let have_glslc = Command::new(&glslc).arg("--version").output().is_ok();

    for name in SHADERS {
        let src = shader_dir.join(name);
        let spv_name = format!("{name}.spv");
        let dst = out_dir.join(&spv_name);
        println!("cargo:rerun-if-changed={}", src.display());
        println!("cargo:rerun-if-changed={}", prebuilt_dir.join(&spv_name).display());

        if have_glslc {
            let status = Command::new(&glslc)
                .args(["-O", "--target-env=vulkan1.2"])
                .arg(&src)
                .arg("-o")
                .arg(&dst)
                .status()
                .expect("failed to run glslc");
            if !status.success() {
                panic!("glslc failed compiling {}", src.display());
            }
            // Keep the prebuilt copy in sync so builds without glslc work.
            let _ = fs::create_dir_all(&prebuilt_dir);
            let _ = copy_if_changed(&dst, &prebuilt_dir.join(&spv_name));
        } else {
            let pre = prebuilt_dir.join(&spv_name);
            if !pre.exists() {
                panic!(
                    "glslc not found and no prebuilt SPIR-V at {}; install shaderc (glslc) or set GLSLC",
                    pre.display()
                );
            }
            fs::copy(&pre, &dst).expect("failed to copy prebuilt shader");
        }
    }
}

fn copy_if_changed(from: &Path, to: &Path) -> std::io::Result<()> {
    let new = fs::read(from)?;
    if let Ok(old) = fs::read(to) {
        if old == new {
            return Ok(());
        }
    }
    fs::write(to, new)
}
