use super::{is_terminal_bundle, is_warp_bundle};

#[test]
fn is_warp_bundle_recognises_warp_channels() {
    assert!(is_warp_bundle("dev.warp.Warp"));
    assert!(is_warp_bundle("dev.warp.WarpDev"));
    assert!(is_warp_bundle("dev.warp.WarpPreview"));
    assert!(is_warp_bundle("dev.warp.WarpOss"));
}

#[test]
fn text_files_are_not_opened_in_terminals() {
    for id in ["dev.warp.Warp-Stable", "dev.swarm.Swarm", "com.apple.Terminal", "com.googlecode.iterm2"] {
        assert!(is_terminal_bundle(id), "{id}");
    }
    for id in ["com.sublimetext.4", "com.microsoft.VSCode", "com.apple.TextEdit"] {
        assert!(!is_terminal_bundle(id), "{id}");
    }
}

#[test]
fn is_warp_bundle_rejects_other_apps() {
    assert!(!is_warp_bundle("com.microsoft.VSCode"));
    assert!(!is_warp_bundle("com.apple.TextEdit"));
    assert!(!is_warp_bundle("dev.zed.Zed"));
    assert!(!is_warp_bundle("invalid"));
    assert!(!is_warp_bundle(""));
}
