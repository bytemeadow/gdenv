//! Godot installation and file management.

use crate::download_client::DownloadClient;
use crate::godot::{GodotSelector, extracted_godot_executable_path, godot_installation_name};
use crate::logging::spinner_style;
use crate::{config::Config, godot_version::GodotVersion};
use anyhow::{Result, anyhow, bail};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::instrument;
use tracing_indicatif::span_ext::IndicatifSpanExt;

/// Error returned when a Godot version has no executable to run.
/// Used to distinguish errors that can be fixed by re-installing Godot.
#[derive(Debug, thiserror::Error)]
enum NoExecutable {
    #[error("Godot {0} is not installed")]
    NotInstalled(GodotVersion),
    #[error("Could not find Godot executable in installation")]
    Missing,
}

/// Returns the path to the installed Godot executable. Installs Godot first if:
/// - it isn't installed
/// - its executable is missing
/// - `force` is set
pub async fn ensure_installed<D: DownloadClient>(
    config: &Config,
    godot: &GodotSelector,
    download_client: &D,
    force: bool,
) -> Result<PathBuf> {
    let version = godot.version();
    if !force {
        match get_executable_path(config, version) {
            Ok(executable) => return Ok(executable),
            Err(error) if !error.is::<NoExecutable>() => return Err(error),
            Err(_) => {}
        }
    }

    // 1. Fetch releases
    let releases = download_client.godot_releases(false, false).await?;

    // 2. Find release & asset
    let release = releases
        .iter()
        .find(|r| r.version == *version)
        .ok_or_else(|| {
            anyhow!(
                "Godot Version '{version}' not found in available releases. \
                 The cache may be out of date. \
                 Use `gdenv godot fetch` to find new releases."
            )
        })?;

    let asset = match godot.asset_name() {
        Some(name) => release.find_asset_by_name(name)?,
        None => release.find_godot_asset(version.is_dotnet, &config.os, &config.arch)?,
    };

    // 3. Download to cache
    let cache_path = config.cache_dir.join(&asset.name);
    if !cache_path.exists() {
        download_client.download_asset(asset, &cache_path).await?;
    }

    // 4. Install
    install_version_from_archive(config, version, &cache_path).await
}

/// Returns the path to the installed Godot executable.
#[instrument(skip_all)]
pub async fn install_version_from_archive(
    config: &Config,
    version: &GodotVersion,
    archive_path: &Path,
) -> Result<PathBuf> {
    let current_span = tracing::Span::current();
    current_span.pb_set_style(&spinner_style("{msg}")?);
    current_span.pb_set_message("Installing...");
    current_span.pb_set_finish_message("Installing... Done");

    let install_path = config
        .installations_dir
        .join(godot_installation_name(version));

    // Remove the existing installation if it exists
    if install_path.exists() {
        tracing::warn!("Reinstalling Godot {version}, replacing the existing installation");
        fs::remove_dir_all(&install_path)?;
    }

    // Create the installation directory
    fs::create_dir_all(&install_path)?;

    tracing::debug!("Extracting archive...");
    extract_zip(archive_path, &install_path)
        .and_then(|()| {
            // Make the Godot executable... executable (Unix only)
            #[cfg(unix)]
            make_executable(&install_path)?;

            find_godot_executable(&install_path, version, &config.os, &config.arch)
        })
        // Don't leave a half-made installation behind: it would count as installed.
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&install_path);
        })
}

fn extract_zip(archive_path: &Path, destination: &Path) -> Result<()> {
    let file = fs::File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let outpath = match file.enclosed_name() {
            Some(path) => destination.join(path),
            None => continue,
        };

        if file.name()?.ends_with('/') {
            // Directory
            fs::create_dir_all(&outpath)?;
        } else {
            // File
            if let Some(p) = outpath.parent()
                && !p.exists()
            {
                fs::create_dir_all(p)?;
            }
            let mut outfile = fs::File::create(&outpath)?;
            std::io::copy(&mut file, &mut outfile)?;
        }

        // Set file permissions on Unix
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = file.unix_mode() {
                fs::set_permissions(&outpath, fs::Permissions::from_mode(mode))?;
            }
        }
    }

    Ok(())
}

#[cfg(unix)]
fn make_executable(install_path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Find the Godot executable and make it executable
    for entry in fs::read_dir(install_path)? {
        let entry = entry?;
        let path = entry.path();

        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            // Look for files that look like Godot executables
            if name.starts_with("Godot") && path.is_file() {
                let mut perms = fs::metadata(&path)?.permissions();
                perms.set_mode(perms.mode() | 0o755); // Add execute permissions
                fs::set_permissions(&path, perms)?;
            }
        }
    }

    Ok(())
}

pub fn uninstall_version(config: &Config, version: &GodotVersion) -> Result<()> {
    let install_path = config
        .installations_dir
        .join(godot_installation_name(version));

    if !install_path.exists() {
        bail!("Godot {} is not installed", version);
    }

    fs::remove_dir_all(&install_path)?;

    Ok(())
}

pub fn set_active_version(config: &Config, version: &GodotVersion) -> Result<()> {
    let install_path = config
        .installations_dir
        .join(godot_installation_name(version));

    if !install_path.exists() {
        bail!("Godot {} is not installed", version);
    }

    // Create new symlink
    update_symlink(&install_path, &config.active_symlink)?;

    // Create executable symlink in bin directory
    create_executable_symlink(config, &install_path, version)?;

    Ok(())
}

fn create_executable_symlink(
    config: &Config,
    install_path: &Path,
    version: &GodotVersion,
) -> Result<()> {
    let godot_executable_symlink = config.bin_dir.join("godot");
    let godot_exe_path = find_godot_executable(install_path, version, &config.os, &config.arch)?;
    update_symlink(&godot_exe_path, &godot_executable_symlink)?;
    Ok(())
}

fn find_godot_executable(
    install_path: &Path,
    version: &GodotVersion,
    os: &str,
    arch: &str,
) -> Result<PathBuf> {
    // First try the expected path based on version info
    let expected_path = extracted_godot_executable_path(version, os, arch);
    let expected_exe = install_path.join(&expected_path);

    if expected_exe.try_exists()? && expected_exe.is_file() {
        return Ok(expected_exe);
    }

    #[cfg(target_os = "macos")]
    {
        // On macOS, the executable is inside Godot.app/Contents/MacOS/Godot
        let godot_app_exe = install_path.join("Godot.app/Contents/MacOS/Godot");
        if godot_app_exe.try_exists()? {
            return Ok(godot_app_exe);
        }
    }

    #[cfg(target_os = "windows")]
    {
        // On Windows, look for .exe files
        for entry in walkdir::WalkDir::new(install_path).max_depth(2) {
            let entry = entry?;
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.starts_with("Godot")
                && name.ends_with(".exe")
            {
                return Ok(path.into());
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        // On Linux, look for executable files starting with Godot
        for entry in walkdir::WalkDir::new(install_path).max_depth(2) {
            let entry = entry?;
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                // Check if it's a Godot executable (may have version info in name)
                if name.starts_with("Godot") && path.is_file() {
                    // Check if it's executable
                    use std::os::unix::fs::PermissionsExt;
                    let metadata = fs::metadata(path)?;
                    let permissions = metadata.permissions();
                    if permissions.mode() & 0o111 != 0 {
                        return Ok(path.into());
                    }
                }
            }
        }
    }

    Err(NoExecutable::Missing.into())
}

pub fn get_active_version(config: &Config) -> Result<Option<GodotVersion>> {
    if !config.active_symlink.exists() {
        return Ok(None);
    }

    // Read the symlink target
    let target = fs::read_link(&config.active_symlink)?;

    // Parse version from the directory name
    if let Some(dir_name) = target.file_name().and_then(|n| n.to_str())
        && let Some(version_part) = dir_name.strip_prefix("godot-")
    {
        let is_dotnet = version_part.ends_with("-dotnet");
        let version_str = version_part.strip_suffix("-dotnet").unwrap_or(version_part);

        if let Ok(version) = GodotVersion::new(version_str, is_dotnet) {
            return Ok(Some(version));
        }
    }

    Ok(None)
}

pub fn list_installed(config: &Config) -> Result<Vec<GodotVersion>> {
    let mut versions = Vec::new();

    if !config.installations_dir.exists() {
        return Ok(versions);
    }

    for entry in fs::read_dir(&config.installations_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }

        if let Some(dir_name) = entry.file_name().to_str()
            && let Some(version_part) = dir_name.strip_prefix("godot-")
        {
            let is_dotnet = version_part.ends_with("-dotnet");
            let version_str = version_part.strip_suffix("-dotnet").unwrap_or(version_part);

            if let Ok(version) = GodotVersion::new(version_str, is_dotnet) {
                versions.push(version);
            }
        }
    }

    versions.sort();
    Ok(versions)
}

pub fn get_executable_path(config: &Config, version: &GodotVersion) -> Result<PathBuf> {
    let install_path = config
        .installations_dir
        .join(godot_installation_name(version));

    if !install_path.try_exists()? {
        bail!(NoExecutable::NotInstalled(version.clone()));
    }

    find_godot_executable(&install_path, version, &config.os, &config.arch)
}

pub fn update_symlink(original: &Path, link: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(link) {
        if metadata.file_type().is_symlink() {
            // On Windows, directory symlinks must be removed with `remove_dir`
            // (RemoveDirectoryW); `remove_file` on one fails with ERROR_ACCESS_DENIED.
            // `Metadata::is_dir()` can't be used to tell them apart: Rust defines it as
            // `!is_symlink() && is_directory()`, which is always false for any symlink.
            // The raw FILE_ATTRIBUTE_DIRECTORY bit (set on the reparse point itself,
            // independent of whether the target exists) is what actually distinguishes them.
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
                if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    fs::remove_dir(link)?;
                } else {
                    fs::remove_file(link)?;
                }
            }
            #[cfg(not(windows))]
            fs::remove_file(link)?;
        } else {
            tracing::warn!(
                "Won't create symlink: Found non-symlink '{}' not overwriting",
                link.to_str().unwrap_or("<unknown_path>")
            );
            return Ok(());
        }
    }

    #[cfg(unix)]
    std::os::unix::fs::symlink(original, link)?;

    #[cfg(windows)]
    {
        if original.is_dir() {
            std::os::windows::fs::symlink_dir(original, link)?;
        } else {
            std::os::windows::fs::symlink_file(original, link)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::mock_download_client::MockDownloadClient;
    use std::fs::File;

    #[tokio::test]
    async fn test_installation_lifecycle() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = MockDownloadClient::config(tmp_dir.path())?;
        let client = MockDownloadClient;
        let version = GodotVersion::new("4.2.1", false)?;
        let godot = GodotSelector::Version(version.clone());
        assert_eq!(list_installed(&config)?.len(), 0);
        ensure_installed(&config, &godot, &client, false).await?;
        assert_eq!(list_installed(&config)?.len(), 1);
        ensure_installed(&config, &godot, &client, false).await?;
        assert_eq!(list_installed(&config)?.len(), 1);
        set_active_version(&config, &version)?;
        assert!(get_active_version(&config)?.is_some());
        get_executable_path(&config, &version)?;
        uninstall_version(&config, &version)?;
        assert_eq!(list_installed(&config)?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_broken_installation_is_reinstalled() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = MockDownloadClient::config(tmp_dir.path())?;
        let godot = GodotSelector::Version(GodotVersion::new("4.2.1", false)?);
        let executable = ensure_installed(&config, &godot, &MockDownloadClient, false).await?;

        fs::remove_file(&executable)?;
        let reinstalled = ensure_installed(&config, &godot, &MockDownloadClient, false).await?;

        assert!(reinstalled.is_file());
        Ok(())
    }

    /// Errors other than a missing executable are returned, not fixed by
    /// reinstalling. A file in place of the installation directory makes the
    /// lookup fail with "not a directory" on Unix; Windows treats it as missing.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_lookup_error_does_not_reinstall() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = MockDownloadClient::config(tmp_dir.path())?;
        let version = GodotVersion::new("4.2.1", false)?;
        let install_path = config
            .installations_dir
            .join(godot_installation_name(&version));
        fs::write(&install_path, "")?;

        let godot = GodotSelector::Version(version);
        let result = ensure_installed(&config, &godot, &MockDownloadClient, false).await;

        assert!(result.is_err());
        assert!(install_path.is_file());
        // A reinstall would have downloaded the archive first. Only look for the
        // archive: `cache_dir` also holds `git_cache/`, which `Config::setup` creates.
        let archive = config
            .cache_dir
            .join("Godot_v4.2.1-stable_linux.x86_64.zip");
        assert!(!archive.try_exists()?);
        Ok(())
    }

    #[tokio::test]
    async fn test_existing_installation_is_reused_unless_forced() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = MockDownloadClient::config(tmp_dir.path())?;
        let godot = GodotSelector::Version(GodotVersion::new("4.2.1", false)?);
        let executable = ensure_installed(&config, &godot, &MockDownloadClient, false).await?;
        let marker = executable.parent().unwrap().join("marker");
        fs::write(&marker, "")?;

        ensure_installed(&config, &godot, &MockDownloadClient, false).await?;
        assert!(marker.exists());
        ensure_installed(&config, &godot, &MockDownloadClient, true).await?;
        assert!(!marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_asset_name_selects_the_downloaded_archive() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = MockDownloadClient::config(tmp_dir.path())?;
        let asset = "Godot_v4.2.1-stable_linux.x86_64.zip";
        let godot = GodotSelector::from_asset_name(asset)?;

        ensure_installed(&config, &godot, &MockDownloadClient, false).await?;

        assert!(config.cache_dir.join(asset).is_file());
        assert!(list_installed(&config)?.contains(godot.version()));
        Ok(())
    }

    #[test]
    fn test_failed_extraction_leaves_no_installation() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = Config::setup(Some(tmp_dir.path()))?;
        let version = GodotVersion::new("4.2.1", false)?;
        let archive = tmp_dir.path().join("no_executable.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        zip.start_file("readme.txt", zip::write::SimpleFileOptions::default())?;
        zip.finish()?;

        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let result = runtime.block_on(install_version_from_archive(&config, &version, &archive));

        assert!(result.is_err());
        assert_eq!(list_installed(&config)?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_unknown_asset_name_override_is_an_error() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let config = MockDownloadClient::config(tmp_dir.path())?;
        let godot = GodotSelector::from_asset_name("Godot_v4.2.1-stable_no_such_platform.zip")?;

        let error = ensure_installed(&config, &godot, &MockDownloadClient, false)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("no asset named"));
        assert_eq!(list_installed(&config)?.len(), 0);
        Ok(())
    }

    #[test]
    fn test_update_symlink_create_new() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let dir = tmp_dir.path();

        let original = dir.join("original");
        let link = dir.join("link");

        File::create(&original)?;

        update_symlink(&original, &link)?;

        assert!(link.exists());
        assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert_eq!(
            fs::read_link(&link)?.canonicalize()?,
            original.canonicalize()?
        );

        Ok(())
    }

    #[test]
    fn test_update_symlink_no_overwrite_regular_file() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let dir = tmp_dir.path();

        let original = dir.join("original");
        let link = dir.join("non-symlink-file-test");

        File::create(&original)?;
        File::create(&link)?;

        update_symlink(&original, &link)?;

        assert!(link.exists());
        assert!(!fs::symlink_metadata(&link)?.file_type().is_symlink());

        Ok(())
    }

    #[test]
    fn test_update_symlink_replace_existing() -> Result<()> {
        let tmp_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let dir = tmp_dir.path();

        let original = dir.join("original");
        let other = dir.join("other");
        let link = dir.join("link");

        File::create(&original)?;
        File::create(&other)?;

        // Create initial symlink
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, &link)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&other, &link)?;

        assert_eq!(fs::read_link(&link)?.canonicalize()?, other.canonicalize()?);

        update_symlink(&original, &link)?;

        assert!(link.exists());
        assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert_eq!(
            fs::read_link(&link)?.canonicalize()?,
            original.canonicalize()?
        );

        Ok(())
    }
}
