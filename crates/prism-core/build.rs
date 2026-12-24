use std::path::PathBuf;
use std::process::Command;

fn main() {
    build_shell_hook();
}

/// Builds the Explorer bridge DLL that `win_key` injects, and exposes its path
/// to the crate as `PRISM_SHELL_HOOK_DLL`.
fn build_shell_hook() {
    println!("cargo:rerun-if-changed=shell-hook/src");
    // Set for the DLL only: `protocol.rs` compiles into both.
    println!("cargo:rustc-check-cfg=cfg(prism_shell_hook)");

    let target = std::env::var("TARGET").expect("Cargo did not provide TARGET");
    if !target.contains("windows") {
        return;
    }

    let source = PathBuf::from("shell-hook/src/lib.rs");
    let output = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo did not provide OUT_DIR"))
        .join("prism_shell_hook.dll");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let status = Command::new(rustc)
        .arg("--crate-name=prism_shell_hook")
        .arg("--crate-type=cdylib")
        .arg("--edition=2021")
        .arg("--target")
        .arg(target)
        .arg("-Cpanic=abort")
        .arg("-Copt-level=s")
        .arg("-Clto=fat")
        .arg("-Ccodegen-units=1")
        .arg("-Cstrip=symbols")
        // Static C runtime: Explorer loads this DLL, and a PC without the VC++ Redistributable
        // has no VCRUNTIME140.dll ("The specified module could not be found"). With its own entry
        // point the DLL takes only `memcpy` and the like from the C runtime, not its startup code.
        .arg("-Ctarget-feature=+crt-static")
        .arg("-Clink-arg=/ENTRY:DllMain")
        .arg("--cfg=prism_shell_hook")
        .arg("-o")
        .arg(&output)
        .arg(source)
        .status()
        .expect("failed to start rustc for the Prism shell hook");
    assert!(
        status.success(),
        "failed to build the Prism shell hook (an unresolved prism_shell_hook_must_not_panic: some code there can panic)"
    );
    println!("cargo:rustc-env=PRISM_SHELL_HOOK_DLL={}", output.display());
}
