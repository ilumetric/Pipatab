//! Stamps the version from git and embeds the application icon.

use std::process::Command;

fn main() {
    // The release workflow and build.bat pass the version explicitly; a bare
    // `cargo build` falls back to `git describe`, then to "dev".
    println!("cargo:rerun-if-env-changed=PIPATAB_VERSION");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    let version = std::env::var("PIPATAB_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            let out = Command::new("git").args(["describe", "--tags", "--always", "--dirty"]).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo:rustc-env=PIPATAB_VERSION={version}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Pipatab");
        res.set("FileDescription", "Pipatab");
        if let Err(e) = res.compile() {
            // The icon is cosmetic: never fail the build over it.
            println!("cargo:warning=could not embed the application icon: {e}");
        }
    }
}
