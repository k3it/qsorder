//! Embeds the application icon into the Windows executable. No-op on other platforms.

fn main() {
    println!("cargo:rerun-if-changed=qsorder.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("qsorder.ico");
        if let Err(e) = res.compile() {
            // Don't fail the build if the resource compiler is unavailable; the exe just
            // ships without an embedded icon.
            println!("cargo:warning=could not embed qsorder.ico: {e}");
        }
    }
}
