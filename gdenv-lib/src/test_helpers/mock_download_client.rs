use crate::config::Config;
use crate::download_client::DownloadClient;
use crate::github::{GitHubAsset, GitHubRelease};
use crate::godot_version::GodotVersion;
use anyhow::Context;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

pub struct MockDownloadClient;

impl MockDownloadClient {
    /// A `Config` with its data directory at `data_dir`, for the platform
    /// every release this client serves has an asset for. Tests that install
    /// from this client use it so they behave the same on every host.
    pub fn config(data_dir: &Path) -> anyhow::Result<Config> {
        Ok(Config {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            ..Config::setup(Some(data_dir))?
        })
    }
}

impl DownloadClient for MockDownloadClient {
    async fn godot_releases(
        &self,
        _force_refresh: bool,
        _partial_fetch: bool,
    ) -> anyhow::Result<Vec<GitHubRelease>> {
        Ok(vec![GitHubRelease {
            version: GodotVersion::new("4.2.1-stable", false)?,
            assets: vec![
                GitHubAsset {
                    name: "Godot_v4.2.1-stable_linux.x86_64.zip".to_string(),
                    browser_download_url: "https://example.com/linux64".to_string(),
                    size: 1000,
                },
                GitHubAsset {
                    name: "Godot_v4.2.1-stable_win64.exe.zip".to_string(),
                    browser_download_url: "https://example.com/windows64".to_string(),
                    size: 1000,
                },
                GitHubAsset {
                    name: "Godot_v4.6.1-stable_macos.universal.zip".to_string(),
                    browser_download_url: "https://example.com/macos".to_string(),
                    size: 1000,
                },
            ],
        }])
    }

    /// Writes an archive laid out like the real `asset`, holding an empty
    /// executable. The layout follows the asset's platform, not the host's.
    async fn download_asset(&self, asset: &GitHubAsset, output_path: &Path) -> anyhow::Result<()> {
        let executable = if asset.name.contains("_macos.") {
            "Godot.app/Contents/MacOS/Godot"
        } else {
            // Linux and Windows archives hold one file named after the asset.
            asset
                .name
                .strip_suffix(".zip")
                .context("asset name does not end in .zip")?
        };

        let mut zip_buffer = Vec::new();
        let mut zip = ZipWriter::new(Cursor::new(&mut zip_buffer));
        zip.start_file(
            executable,
            SimpleFileOptions::default().unix_permissions(0o755),
        )?;
        zip.finish()?;

        fs::write(output_path, zip_buffer)
            .context(format!("Failed to write zip file: {:?}", output_path))?;
        Ok(())
    }
}
