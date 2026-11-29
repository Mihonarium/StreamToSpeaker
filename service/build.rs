//! Embeds the application's icon and name into the executable on Windows.
//!
//! Without this the exe carries no icon resource, so Explorer, the Start
//! Menu and any shortcut fall back to the generic default. The window and
//! tray icons are set at runtime and are a separate concern — this one is
//! what the file itself looks like on disk.
fn main() {
    // CI bakes the release tag in via STS_RELEASE_VERSION on tag builds
    // (option_env! in lib.rs). Declare it so a cached target/ from a
    // non-tag build is never reused with the old (empty) value.
    println!("cargo:rerun-if-env-changed=STS_RELEASE_VERSION");
    // The commit a CI build is made from goes into crash records (lib.rs
    // build_commit).
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");

    // In a build script `cfg(windows)` is the machine doing the build, not
    // the target: only a build on Windows embeds the icon. A Windows exe
    // cross-built elsewhere (the checks run on Linux do that) gets none;
    // releases are built on Windows.
    #[cfg(windows)]
    {
        const ICON: &str = "../assets/StreamToSpeaker.ico";
        println!("cargo:rerun-if-changed={ICON}");

        // Fail loudly. A resource compiler comes with the Windows SDK,
        // which is already required to build this project, so if it is
        // missing the build environment is broken — and the failure mode
        // if we merely warned is a release binary that silently ships
        // with no icon.
        let mut res = winresource::WindowsResource::new();
        res.set_icon(ICON);
        // The name Windows shows wherever it names the program itself:
        // Task Manager, the firewall's question and its list of allowed
        // apps. Left alone, both are the package's name.
        res.set("FileDescription", "Stream To Speaker");
        res.set("ProductName", "Stream To Speaker");
        res.compile().unwrap_or_else(|e| {
            panic!(
                "failed to embed {ICON} into the executable: {e}\n\
                 A resource compiler (rc.exe from the Windows SDK, or windres) \
                 must be on PATH. Building without it would produce a binary \
                 with no icon in Explorer, the Start Menu or shortcuts."
            )
        });
    }
}
