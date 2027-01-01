use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/aerodrop.rc");
    println!("cargo:rerun-if-changed=assets/aerodrop.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc_path = manifest_dir.join("assets").join("aerodrop.rc");
    let ico_path = manifest_dir.join("assets").join("aerodrop.ico");
    if !rc_path.exists() || !ico_path.exists() {
        println!("cargo:warning=aerodrop icon assets missing; skipping Windows icon embedding");
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res_obj = out_dir.join("aerodrop_res.o");

    let windres = ["llvm-windres", "windres"]
        .into_iter()
        .find(|tool| {
            Command::new(tool)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        });

    let Some(windres) = windres else {
        println!("cargo:warning=no windres/llvm-windres found; skipping Windows icon embedding");
        return;
    };

    let status = Command::new(windres)
        .current_dir(manifest_dir.join("assets"))
        .arg("-i")
        .arg("aerodrop.rc")
        .arg("-O")
        .arg("coff")
        .arg("-o")
        .arg(&res_obj)
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bin=aerodrop={}", res_obj.display());
        }
        Ok(s) => {
            println!("cargo:warning={windres} exited with {s}; skipping Windows icon embedding");
        }
        Err(e) => {
            println!("cargo:warning=failed to run {windres}: {e}; skipping Windows icon embedding");
        }
    }
}
