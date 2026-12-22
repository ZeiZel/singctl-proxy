//! Optional macOS system extension executable. Packaged as a
//! `.systemextension` bundle beside the single `singctl` executable; this
//! target is not part of the core one-binary CLI/GUI build.

fn main() {
    #[cfg(target_os = "macos")]
    {
        if let Err(e) = singctl_platform::netext_provider::run_system_extension() {
            eprintln!("singctl-netext: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!(
            "singctl-netext: macOS Network Extension is supported only on macOS; this host has no NetworkExtension framework"
        );
        std::process::exit(1);
    }
}
