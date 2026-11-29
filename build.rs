//! Build script: embed a `requireAdministrator` manifest, application icon,
//! and PE version metadata (`VS_VERSION_INFO`) into the Windows executable.
//!
//! The manifest is embedded for all Windows targets (`embed-manifest` needs no
//! external tools, so Linux `cargo check --target x86_64-pc-windows-gnu` works).
//! Icon and version resources use `winresource`, which runs on Windows hosts
//! (where `rc.exe` / `windres` is available) and is skipped during off-Windows
//! type-checking unless `RC_PATH` or `WINDRES` is explicitly provided.

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        use embed_manifest::manifest::ExecutionLevel;
        use embed_manifest::{embed_manifest, new_manifest};

        embed_manifest(
            new_manifest("CapCut.Blocker")
                .requested_execution_level(ExecutionLevel::RequireAdministrator),
        )
        .expect("failed to embed Windows manifest");

        let has_rc = cfg!(windows)
            || std::env::var_os("RC_PATH").is_some()
            || std::env::var_os("WINDRES").is_some();
        if has_rc {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/icon.ico")
                .set_language(0x0409)
                .set("ProductName", "CapCut Update Blocker")
                .set("FileDescription", "CapCut Update Blocker")
                .set("OriginalFilename", "capcut-blocker.exe")
                .set("InternalName", "capcut-blocker")
                .set("CompanyName", "kawishkamd")
                .set(
                    "LegalCopyright",
                    "Copyright (c) 2026 kawishkamd (MIT License)",
                )
                .set(
                    "Comments",
                    "https://github.com/kawishkamd/capcut-update-stop",
                );
            res.compile().expect("failed to compile Windows resources");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
}
