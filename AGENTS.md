# Prism agent instructions

## Rust builds

- Prefer [Flint](https://github.com/Ataraxy-Labs/flint) for local Rust compilation on a supported host when the crate builds there. Start with `flint check --locked -p <crate>`. Try `flint build --locked -p <crate>` for repeat builds across worktrees. Compare with Cargo before assuming Flint is faster for incremental builds.
- Use native Cargo on Windows for now. Flint revision `cc60fe2` does not ship a Windows binary, and its CLI fails to compile under MSVC, so `--llvm` is not a workaround. Recheck when upstream adds Windows host support. Do not change Prism's panic behavior to enable Flint code generation.
- `prism-vocab` is a candidate for Flint on Linux or macOS. A check there does not validate the Windows launcher. Keep native Windows tests, CI, performance measurements, packaging, and releases on their existing Cargo commands. Run `cargo fmt` directly because Flint passes it through unchanged.
