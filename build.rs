fn main() {
    println!("cargo:rerun-if-env-changed=RIDGECAST_RELEASE_PUBLIC_KEY_HEX");
    embed_application_icon();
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
