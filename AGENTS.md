# Notes for AI coding agents

- **What this is:** VIctory (a runtime that runs the title's Xbox Series build) built as a Windows program, run on Apple Silicon under Wine and Rosetta 2; the picture goes to Metal through a bridge of our own (`VICTORY_GPU=metal`, `tools/macos/metal-bridge.sh`; Apple's D3DMetal is installed for its shader converter). Rust workspace. The working branch is `development`.
- **Start with:** `README.md` (status, how to run), `DEVELOPING.md` (rules, measuring), `WHATS-NEW.md` (latest changes), `docs/macos.md` (every Mac problem and fix), `docs/architecture.md` (VIctory's design).
- **Code map:**
  - `crates/victory-loader`: maps and patches the game image.
  - `crates/victory-hle`: the console runtime.
  - `crates/victory-gpu`: D3D12.X to D3D12, and to Metal through the bridge (`src/metal/`).
  - `crates/victory-shader`: the shader recompiler.
  - `tools/macos/`: the Wine build, the launchers and the test runner.
- **Commands:**
  - `cargo test --workspace --exclude victory-gpu --exclude victory-hle --exclude victory` (native tests; `victory-gpu` has no build for the Mac's own target, nor have `victory-hle` and the application, which depend on it)
  - `tools/macos/test-wine.sh --workspace` (under Wine: the tests of `victory-gpu`, `victory-hle` and the application run only here)
  - `cargo xtask policy` (the repository's rules)
  - `tools/macos/forjavi-play.sh zverdvd '<exe>'` (run with the main profile, `tools/macos/profile-zverdvd.txt`; `zverdvd_eco` instead is the same with the lines of `profile-zverdvd_eco.txt` over it, for Macs with 16 GB and chips that are not a Max)
- **Hard rule:** nothing from the game in git (executables, shaders, textures, keys, dumps, screenshots). The game files are the user's own, outside the repository.
- **Conventions:**
  - One fix per commit, with its source at the start of the message (`from <fork> <hash>:` or `mac:`).
  - New behaviour behind a `VICTORY_*` switch, off until measured.
  - Mac-only code kept apart, so fixes from the Windows forks still apply.
