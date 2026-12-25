//! Ultty as a macOS app: its Dock icon, and starting from Finder.
//!
//! `scripts/macos-app-bundle.sh` makes `Ultty.app`, whose icon macOS reads
//! from the bundle. Started as a bare binary from a shell there is no bundle,
//! so the running app sets its own icon ([`set_dock_icon`]).

use std::path::Path;

/// Whether `exe` is the executable of an app bundle:
/// `<name>.app/Contents/MacOS/<exe>`.
fn is_bundle_executable(exe: &Path) -> bool {
    let mut above = exe.ancestors().skip(1);
    let mut next_is = |matches: &dyn Fn(&Path) -> bool| above.next().is_some_and(matches);
    next_is(&|dir| dir.ends_with("MacOS"))
        && next_is(&|dir| dir.ends_with("Contents"))
        && next_is(&|dir| dir.extension().is_some_and(|ext| ext == "app"))
}

/// Whether this process runs from a macOS app bundle. Finder, the Dock and
/// Spotlight start an app without the user's shell environment, so shells it
/// opens have to be login shells to find what the user installed.
pub fn runs_from_bundle() -> bool {
    static FROM_BUNDLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(target_os = "macos")
        && *FROM_BUNDLE
            .get_or_init(|| std::env::current_exe().is_ok_and(|exe| is_bundle_executable(&exe)))
}

/// Finder starts apps in `/`; open shells in the home directory instead.
/// Call it before starting any thread.
pub fn leave_root_directory() {
    let in_root = || std::env::current_dir().is_ok_and(|dir| dir == Path::new("/"));
    if !runs_from_bundle() || !in_root() {
        return;
    }
    if let Some(Err(error)) = dirs::home_dir().map(std::env::set_current_dir) {
        tracing::warn!("cannot start in the home directory: {error}");
    }
}

/// Give the running app Ultty's icon in the Dock and the app switcher. In a
/// bundle macOS already shows the bundle's.
#[cfg(target_os = "macos")]
pub fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    static ICON: &[u8] = include_bytes!("../../../../dist/macos/ultty-512.png");

    if runs_from_bundle() {
        return;
    }
    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    let Some(icon) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(ICON)) else {
        tracing::warn!("cannot decode the Dock icon");
        return;
    };
    // SAFETY: called on the main thread, as `main_thread` shows, with an image that is alive for the call and that AppKit retains.
    unsafe { NSApplication::sharedApplication(main_thread).setApplicationIconImage(Some(&icon)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_executable_inside_an_app_is_in_a_bundle() {
        for (exe, expected) in [
            ("/Applications/Ultty.app/Contents/MacOS/ultty", true),
            ("/Users/a/.local/bin/ultty", false),
            ("/Applications/Ultty.app/Contents/Resources/ultty", false),
            ("/src/MacOS/ultty", false),
            ("/src/Contents/MacOS/ultty", false),
            ("ultty", false),
        ] {
            assert_eq!(is_bundle_executable(Path::new(exe)), expected, "{exe}");
        }
    }
}
