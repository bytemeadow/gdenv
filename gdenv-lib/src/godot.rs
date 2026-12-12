//! Utility functions for working with downloaded Godot releases.

use crate::godot_version::GodotVersion;

/// The start of an editor archive name, `Godot_v<version>[_stable]_[mono_]`,
/// with the version and the `mono_` marker captured by name.
pub const ASSET_NAME_PREFIX: &str = r"Godot_v(?P<version>[^_]+)(?:_stable)?_(?P<mono>mono_)?";

/// Get the platform suffix for the current OS and architecture
pub fn platform_suffix(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("windows", "x86_64") => "win64.exe",
        ("windows", "x86") => "win32.exe",
        ("macos", _) => "macos.universal", // macOS universal binaries work on both Intel and Apple Silicon
        ("linux", "x86_64") => "linux.x86_64",
        ("linux", "x86") => "linux.x86_32",
        ("linux", "arm") => "linux.arm32",
        ("linux", "aarch64") => "linux.arm64",
        // Fallbacks for common cases
        ("windows", _) => "win64.exe",  // Default to 64-bit on Windows
        ("linux", _) => "linux.x86_64", // Default to x86_64 on Linux
        _ => "linux.x86_64",            // Ultimate fallback
    }
}

/// Regex fragments identifying the editor archive for a platform, in order of
/// preference (earlier entries win; later ones are compatible fallbacks such as
/// x64 builds on Windows ARM or Intel builds on Apple Silicon via Rosetta).
///
/// Each fragment must match the whole platform part of an asset name, i.e. the
/// text between `Godot_v<version>[_mono]_` and the optional `.exe` and the `.zip`
/// extension. Names with anything extra there (`.debugsymbols`, `.dSYM`,
/// `_headless`, `_server`, `_export_templates`, ...) never match, so new
/// artifact types are ignored by default. An empty list means "unsupported".
pub fn editor_platform_tokens(os: &str, arch: &str) -> Vec<&'static str> {
    const LINUX_X86_64: &str = r"linux[._]x86_64|x11[._]64|linux\.64";
    const LINUX_X86_32: &str = r"linux[._]x86_32|x11[._]32|linux\.32";
    match (os, arch) {
        ("windows", "x86") => vec!["win32"],
        ("windows", "aarch64") => vec!["windows_arm64", "win64"],
        ("windows", _) => vec!["win64"],
        ("macos", "x86_64") => vec![
            r"(?:macos|osx)\.universal",
            r"macos\.x86_64",
            r"osx\.64|osx64|osx\.fat",
        ],
        ("macos", _) => vec![
            r"(?:macos|osx)\.universal",
            r"macos\.arm64",
            r"osx\.64|osx64|osx\.fat",
        ],
        ("linux", "x86") => vec![LINUX_X86_32],
        ("linux", "arm") => vec![r"linux[._]arm32"],
        ("linux", "aarch64") => vec![r"linux[._]arm64"],
        ("linux", _) => vec![LINUX_X86_64],
        _ => vec![],
    }
}

/// Get the expected executable path within the extracted directory
pub fn extracted_godot_executable_path(version: &GodotVersion, os: &str, arch: &str) -> String {
    match os {
        "macos" => {
            if version.is_dotnet {
                "Godot_mono.app/Contents/MacOS/Godot".to_string()
            } else {
                "Godot.app/Contents/MacOS/Godot".to_string()
            }
        }
        "windows" => {
            let version_part = version.as_godot_version_str();
            if version.is_dotnet {
                format!(
                    "Godot_v{}_mono_{}/Godot_v{}_mono_{}.exe",
                    version_part, "win64", version_part, "win64"
                )
            } else {
                format!("Godot_v{}_{}.exe", version_part, "win64")
            }
        }
        "linux" => {
            let version_part = version.as_godot_version_str();
            let platform_suffix = platform_suffix(os, arch);
            if version.is_dotnet {
                // Dotnet versions extract to a subfolder
                let folder_name = format!("Godot_v{version_part}_mono_{platform_suffix}");
                let exe_name = format!("Godot_v{version_part}_mono_{platform_suffix}");
                format!("{folder_name}/{exe_name}")
            } else {
                // Non-dotnet versions extract directly
                format!("Godot_v{version_part}_{platform_suffix}")
            }
        }
        _ => {
            // Fallback - just look for Godot executable
            "Godot".to_string()
        }
    }
}

pub fn godot_installation_name(version: &GodotVersion) -> String {
    if version.is_dotnet {
        format!("godot-{}-dotnet", version.as_godot_version_str())
    } else {
        format!("godot-{}", version.as_godot_version_str())
    }
}

pub fn godot_archive_name(version: &GodotVersion) -> String {
    let platform_suffix = platform_suffix(std::env::consts::OS, std::env::consts::ARCH);
    let version_part = version.as_godot_version_str();

    if version.is_dotnet {
        format!("Godot_v{version_part}_mono_{platform_suffix}.zip")
    } else {
        format!("Godot_v{version_part}_{platform_suffix}.zip")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn test_archive_names() -> Result<()> {
        let v1 = GodotVersion::new("4.2.1", false)?;
        let archive = godot_archive_name(&v1);
        assert!(archive.contains("Godot_v4.2.1-stable_"));
        assert!(archive.ends_with(".zip"));

        let v2 = GodotVersion::new("4.3.0-beta2", true)?;
        let archive = godot_archive_name(&v2);
        assert!(archive.contains("Godot_v4.3-beta2_mono_"));
        assert!(archive.ends_with(".zip"));

        let v2 = GodotVersion::new("4.0.0-rc5", true)?;
        let archive = godot_archive_name(&v2);
        assert!(archive.contains("Godot_v4.0-rc5_mono_"));
        assert!(archive.ends_with(".zip"));
        Ok(())
    }

    #[test]
    fn test_platform_suffix_detection() {
        // Test that we get a valid platform suffix (this tests the current system)
        let suffix = platform_suffix(std::env::consts::OS, std::env::consts::ARCH);
        assert!(!suffix.is_empty());

        // Should be one of the expected patterns
        let valid_suffixes = [
            "win64.exe",
            "win32.exe",
            "macos.universal",
            "linux.x86_64",
            "linux.x86_32",
            "linux.arm32",
            "linux.arm64",
        ];
        assert!(
            valid_suffixes.contains(&suffix),
            "Got unexpected suffix: {suffix}"
        );
    }

    #[test]
    fn test_editor_platform_tokens_for_current_system() {
        let tokens = editor_platform_tokens(std::env::consts::OS, std::env::consts::ARCH);
        assert!(!tokens.is_empty());
        for token in &tokens {
            assert!(regex::Regex::new(token).is_ok(), "invalid regex: {token}");
        }
    }

    #[test]
    fn test_executable_path_construction() -> Result<()> {
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;

        // Test that we can construct executable paths
        let v1 = GodotVersion::new("4.2.1", false)?;
        let exe_path = extracted_godot_executable_path(&v1, os, arch);
        assert!(!exe_path.is_empty());

        let v2 = GodotVersion::new("4.2.1", true)?;
        let dotnet_exe_path = extracted_godot_executable_path(&v2, os, arch);
        assert!(!dotnet_exe_path.is_empty());

        // Paths should be different for dotnet vs non-dotnet
        assert_ne!(exe_path, dotnet_exe_path);
        Ok(())
    }

    #[test]
    fn test_installation_name() -> Result<()> {
        // Test .NET versions
        let v5 = GodotVersion::new("4.2.1", true)?;
        assert_eq!(v5.to_string(), "4.2.1-stable (.NET)");
        assert_eq!(godot_installation_name(&v5), "godot-4.2.1-stable-dotnet");
        Ok(())
    }
}
