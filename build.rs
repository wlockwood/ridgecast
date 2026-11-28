use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-env-changed=RIDGECAST_RELEASE_PUBLIC_KEY_HEX");
    let mut itm_build = cxx_build::bridge("src/engine/itm.rs");
    // Debug-only tracing inside the C++ ITM core; release builds compile it out.
    if std::env::var("PROFILE").as_deref() == Ok("debug") {
        itm_build.define("RIDGECAST_ITM_DEBUG_INSTRUMENT", None);
    }
    itm_build
        .file("cpp/itm_core.cpp")
        .file("cpp/ntia_itm.cpp")
        // Frozen pre-scratch-buffer (allocating) ITM bridge, kept as a test reference. It is
        // linked into every build, not only tests, because cxx_build compiles one library.
        .file("tests/fixtures/itm_scratch_reference.cpp")
        .include("cpp")
        .compile("ridgecast-itm");

    println!("cargo:rerun-if-changed=src/engine/itm.rs");
    println!("cargo:rerun-if-changed=cpp/itm_core.cpp");
    println!("cargo:rerun-if-changed=cpp/itm_core.h");
    println!("cargo:rerun-if-changed=cpp/ntia_itm.cpp");
    println!("cargo:rerun-if-changed=cpp/itm_scratch.h");
    println!("cargo:rerun-if-changed=tests/fixtures/itm_scratch_reference.cpp");

    cxx_build::bridge("src/engine/p1812_complete.rs")
        .file("cpp/p1812_complete.cpp")
        .file("cpp/third_party/crc_p1812/ITURP_1812.cpp")
        .file("cpp/third_party/crc_p1812/ITURP_452_1812_common.cpp")
        .file("cpp/third_party/crc_p1812/ITURP_2001.cpp")
        .file("cpp/third_party/crc_p1812/ITURP_DigitalMaps.cpp")
        .include("cpp")
        .include("cpp/third_party/crc_p1812")
        .std("c++17")
        .compile("ridgecast-p1812-complete");
    println!("cargo:rerun-if-changed=src/engine/p1812_complete.rs");
    println!("cargo:rerun-if-changed=cpp/p1812_complete.cpp");
    println!("cargo:rerun-if-changed=cpp/p1812_complete.h");
    println!("cargo:rerun-if-changed=cpp/third_party/crc_p1812");

    embed_application_icon();
    emit_build_stamp();
}

/// Stamps the application logo into the executable's Windows resources.
///
/// `ViewportBuilder::with_icon` only reaches the window once the process is
/// running; Explorer, the taskbar's pinned entry and the Start menu shortcut
/// read the icon out of the binary instead. A missing resource compiler is a
/// cosmetic loss, not a build failure, so this only warns.
#[cfg(windows)]
fn embed_application_icon() {
    println!("cargo:rerun-if-changed=branding/ridgecast.ico");
    if let Err(error) = winresource::WindowsResource::new()
        .set_icon("branding/ridgecast.ico")
        .compile()
    {
        println!("cargo:warning=Cannot embed the application icon: {error}");
    }
}

#[cfg(not(windows))]
fn embed_application_icon() {}

/// Bakes the current commit and build date into the binary so a running build can
/// be traced back to the source it came from.
fn emit_build_stamp() {
    let hash = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let dirty = match git(&["status", "--porcelain", "--untracked-files=no"]) {
        Some(status) if !status.is_empty() => "-dirty",
        _ => "",
    };
    let commit_date = git(&["log", "-1", "--date=format:%Y-%m-%d", "--format=%cd"])
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=RIDGECAST_GIT_HASH={hash}{dirty}");
    println!("cargo:rustc-env=RIDGECAST_COMMIT_DATE={commit_date}");
    println!("cargo:rustc-env=RIDGECAST_BUILD_DATE={}", build_date_utc());

    // Rebuild the stamp whenever the checked-out commit changes. `git status`
    // dirtiness is only sampled at build time; a rebuild of any source file
    // refreshes it, which is close enough for a build identifier.
    if let Some(git_dir) = git(&["rev-parse", "--git-dir"]) {
        println!("cargo:rerun-if-changed={git_dir}/HEAD");
        if let Some(head_ref) = git(&["symbolic-ref", "--quiet", "HEAD"]) {
            println!("cargo:rerun-if-changed={git_dir}/{head_ref}");
        }
    }
}

/// Runs `git` and returns trimmed stdout, or `None` if git is missing or fails (for example
/// when building from a source archive with no repository).
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    Some(text)
}

/// Current UTC date as `YYYY-MM-DD`, without pulling in a date/time crate.
fn build_date_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's `civil_from_days`: days since the Unix epoch -> (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
