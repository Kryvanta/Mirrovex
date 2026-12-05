//! Embeds the multi-resolution application icon into Windows `.exe` binaries.

use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("icon.ico");
    if !ico_path.exists() {
        println!(
            "cargo:warning=missing assets/icon.ico; Windows binary will have no embedded icon"
        );
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("icon.rc");
    let obj_path = out_dir.join("icon.o");
    let escaped = ico_path.to_string_lossy().replace('\\', "/");
    fs::write(&rc_path, format!("1 ICON \"{escaped}\"\n")).expect("write icon.rc");

    let windres = env::var("WINDRES").unwrap_or_else(|_| {
        if Command::new("x86_64-w64-mingw32-windres")
            .arg("--version")
            .output()
            .is_ok()
        {
            "x86_64-w64-mingw32-windres".to_string()
        } else {
            "windres".to_string()
        }
    });

    let status = Command::new(&windres)
        .arg(&rc_path)
        .arg("-O")
        .arg("coff")
        .arg("-o")
        .arg(&obj_path)
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={}", obj_path.display());
        }
        Ok(s) => {
            println!("cargo:warning={windres} exited with {s}; Windows binary will have no icon");
        }
        Err(e) => {
            println!(
                "cargo:warning=failed to run {windres}: {e}; Windows binary will have no icon"
            );
        }
    }
}
