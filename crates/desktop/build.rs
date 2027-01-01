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
    let assets_dir = manifest_dir.join("assets");

    // On MSVC targets (e.g. GitHub Actions windows-latest), prefer Windows SDK rc.exe.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let rc_tool = find_windows_sdk_tool("rc.exe");
        if let Some(rc) = rc_tool {
            let res_path = out_dir.join("aerodrop_res.res");
            let status = Command::new(&rc)
                .current_dir(&assets_dir)
                .arg("/nologo")
                .arg("/fo")
                .arg(&res_path)
                .arg("aerodrop.rc")
                .status();
            match status {
                Ok(s) if s.success() => {
                    println!("cargo:rustc-link-arg-bin=aerodrop={}", res_path.display());
                    return;
                }
                Ok(s) => {
                    println!("cargo:warning={} exited with {s}; trying windres fallback", rc.display());
                }
                Err(e) => {
                    println!("cargo:warning=failed to run {}: {e}; trying windres fallback", rc.display());
                }
            }
        }
    }

    let res_obj = out_dir.join("aerodrop_res.o");
    let windres = [
        PathBuf::from("llvm-windres"),
        PathBuf::from("windres"),
        PathBuf::from(r"C:\Program Files\LLVM\bin\llvm-windres.exe"),
    ]
    .into_iter()
    .find(|tool| {
        Command::new(tool)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    });

    let Some(windres) = windres else {
        println!("cargo:warning=no rc.exe/windres/llvm-windres found; skipping Windows icon embedding");
        return;
    };

    let status = Command::new(&windres)
        .current_dir(&assets_dir)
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
            println!("cargo:warning={} exited with {s}; skipping Windows icon embedding", windres.display());
        }
        Err(e) => {
            println!("cargo:warning=failed to run {}: {e}; skipping Windows icon embedding", windres.display());
        }
    }
}

fn find_windows_sdk_tool(exe_name: &str) -> Option<PathBuf> {
    if Command::new(exe_name)
        .arg("/?")
        .output()
        .is_ok()
    {
        return Some(PathBuf::from(exe_name));
    }
    let kits_bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&kits_bin)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("10."))
        })
        .collect();
    versions.sort();
    versions.reverse();
    versions
        .into_iter()
        .map(|v| v.join("x64").join(exe_name))
        .find(|p| p.is_file())
}
