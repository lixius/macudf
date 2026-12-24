/// Returns true if `name` is a macOS system metadata/junk file that should NEVER be
/// burned onto a write-once CD-R / DVD-R, and should instead live only in ephemeral RAM.
pub fn is_macos_junk_name(name: &str) -> bool {
    if name.starts_with("._") {
        return true;
    }
    matches!(
        name,
        ".DS_Store"
            | ".Spotlight-V100"
            | ".fseventsd"
            | ".Trashes"
            | ".TemporaryItems"
            | ".VolumeIcon.icns"
            | ".ql_disablethumbnails"
            | ".com.apple.timemachine.donotpresent"
            | ".DocumentRevisions-V100"
            | ".PKInstallSandboxManager"
            | ".PKInstallSandboxManager-SystemSoftware"
            | ".metadata_never_index"
            | ".metadata_never_index_unless_rootfs"
            | "Icon\r"
    )
}
