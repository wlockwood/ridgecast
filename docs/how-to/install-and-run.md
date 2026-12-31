# Install and run RidgeCast

Windows release tooling produces a portable ZIP and can also produce a per-user
installer. Use the assets offered by the [release repository](https://github.com/wlockwood/ridgecast/releases);
building from source remains available on Windows, macOS and Linux.

## Windows packages

For a release containing `RidgeCast-vVERSION-windows-x64-setup.exe`, run the
installer as your normal user. It installs desktop, MCP, CLI and offline documentation
under `%LOCALAPPDATA%\Programs\RidgeCast` and creates Start Menu and uninstall entries.
Open RidgeCast from the Start menu after setup. The desktop uses `%LOCALAPPDATA%\RidgeCast\workspace` as its writable
working directory. Launching directly from the installation directory also uses
that workspace. An explicit project working directory is preserved.

An upgrade uses the same application identity and replaces packaged files.
Uninstall removes application files and shortcuts while retaining networks,
preferences and caches. Repair by rerunning the installer for the same version.
No YAML or JSON file associations are claimed.

If an installer is not offered, or for portable use, download the
`RidgeCast-vVERSION-windows-x64.zip` asset, extract it into a writable directory, and run
`ridgecast.exe`. Use [ridgecast-cli.exe](../reference/command-line.md) for scripts
or [ridgecast-mcp.exe](drive-ridgecast-from-an-ai-assistant.md) for an assistant.
All three executables accept
`--help` and `--version`. A source checkout and Rust are unnecessary for packages.

## Requested update checks

Open **Help → Check for Updates** and choose **Check now**. No check runs by
default, and **Work Offline** blocks feed/download requests. Stable releases are
the default; prereleases require selecting the explicit option.

Automatic installation requires a public release key pinned into the application
and a matching Ed25519-signed version/platform/asset-digest manifest. Builds without
that trust root display the reason and keep manual release downloads available.
After reviewing notes, download a verified payload, then explicitly choose
**Install after closing RidgeCast**. Resolve the unsaved-work dialog and close
any running MCP and CLI processes. Replacement waits for all three programs to exit. Canceling
the unsaved-work dialog keeps the payload staged and starts no replacement helper.

The update journal retains previous application files for rollback and does not
change projects, preferences, caches or the working directory. To recover an
interrupted or unwanted update, close the desktop, MCP and CLI and run the installed desktop
with `--rollback-update`. Successful later updates archive older recovery journals
inside their corresponding `.ridgecast-rollback-*` directories; keep these while
you need their previous files. Helper success or failure appears in the update
window on the next launch and is recorded in `.ridgecast-update-status.json`
beside the application. Manual portable installation remains available.

## Portable Linux and macOS builds

Under [0.6.0 release assets](https://github.com/wlockwood/ridgecast/releases/tag/v0.6.0),
choose `RidgeCast-0.6.0-linux-x64.tar.gz` for Linux x64 or
`RidgeCast-0.6.0-macos-arm64.tar.gz` for Apple silicon Macs. Download the
matching `.sha256` file into the same folder. Replace `NAME` in these commands
with the archive name up to `.tar.gz`. Verify with `sha256sum -c NAME.tar.gz.sha256`
on Linux or `shasum -a 256 -c NAME.tar.gz.sha256` on macOS. Extract with
`tar -xzf NAME.tar.gz`. Keep the directory together and start
`./RidgeCast/ridgecast`. The directory also contains `ridgecast-cli`,
`ridgecast-mcp`, the example network, licenses and offline docs.

Linux needs a compatible graphics stack and the shared libraries used by the
build. Use `ldd RidgeCast/ridgecast` to identify missing libraries. The Linux
archive is built on Ubuntu 22.04 and needs glibc 2.35 or newer, as found in
Ubuntu 22.04 and Debian 12. Debian 11 and Ubuntu 20.04 are too old.

CI archives are unsigned and the macOS build is not notarized. If macOS refuses
to open the programs, remove the quarantine attribute from the extracted
directory with `xattr -dr com.apple.quarantine RidgeCast`.

## Source prerequisites

- Rust 1.95 or newer
- Git
- A C++17-capable compiler for the bundled ITM and LERC implementations
- LLVM/libclang for generating LERC bindings during a source build
- A desktop graphics environment with WebGPU support

Platform-specific requirements:

- **Windows:** Visual Studio 2022 Build Tools with **Desktop development with
  C++**, plus the default Rust MSVC toolchain.
- **macOS:** Xcode Command Line Tools, installed with
  `xcode-select --install`.
- **Ubuntu/Debian:**

  ```bash
  sudo apt-get update
  sudo apt-get install -y build-essential pkg-config libxkbcommon-dev libgtk-3-dev libclang-dev
  ```

Other Linux distributions need equivalent C/C++ compiler, X11, xkbcommon, and
GTK development packages.

Install Rust through [rustup](https://rustup.rs/) if needed. Before building,
check the tools in the terminal you will use:

```text
rustc --version
rustc -vV
rustup show active-toolchain
git --version
```

The Rust version must meet the 1.95 minimum. On Windows, the host/active native
toolchain must use `pc-windows-msvc`, rather than `pc-windows-gnu`. In Visual
Studio Installer, confirm **Desktop development with C++** includes the MSVC
tools and a Windows SDK; see the official
[MSVC prerequisites](https://rust-lang.github.io/rustup/installation/windows-msvc.html).

The numerical LiDAR raster reader builds the vendored LERC decoder. Install
LLVM/libclang before building from source. If its shared library is not found,
set `LIBCLANG_PATH` to its library directory; a typical Windows location is
`C:\Program Files\LLVM\bin`. Packaged application users do not need this build
tool installed.

The repository supplies `-DLERC_STATIC` for the bundled static library. If you
set your own `CXXFLAGS`, include that define as well, especially with MSVC.

## Build and launch

First download or clone this repository, then open a terminal in its top-level
directory (the directory containing `Cargo.toml`). Run:

```bash
cargo run --release
```

The first build compiles both Rust and the bundled C++ ITM implementation and
can take several minutes. For a quicker development compile, use `cargo run`,
but expect propagation calculations to be substantially slower.

No API keys are required for built-in data sources. Internet access is needed
only for data that is not already cached.

RidgeCast is a graphical application. A headless shell or remote terminal cannot
display its window without a desktop session and graphics forwarding.

## Verify the installation

Confirm that the application window opens and the map can be panned and zoomed.
Then continue with [Plan your first network](../tutorials/plan-your-first-network.md).
