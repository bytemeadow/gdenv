//! Download client implementation for GitHub releases.

use crate::config::Config;
use crate::download_client::DownloadClient;
use crate::godot::{ASSET_NAME_PREFIX, editor_platform_tokens};
use crate::godot_version::GodotVersion;
use crate::logging::{progress_bar_style, spinner_style};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use colored::Colorize;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::Path;
use tokio::io::AsyncWriteExt;
use tracing::instrument;
use tracing_indicatif::span_ext::IndicatifSpanExt;

pub const CACHE_VALIDITY_DAYS: u64 = 7;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GitHubRelease {
    pub version: GodotVersion,
    pub assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GitHubAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

/// Matches the GitHub API JSON response for a single release
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct GitHubReleaseJson {
    pub tag_name: String,
    pub assets: Vec<GitHubAssetJson>,
}

/// Matches the GitHub API JSON response for a single release asset
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct GitHubAssetJson {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

impl GitHubRelease {
    /// Find the Godot editor archive for the given platform.
    ///
    /// This is an allow-list: only names matching the editor archive shape are
    /// considered, so other artifacts (debug symbols, headless builds,
    /// templates, ...) are never matched.
    pub fn find_godot_asset(&self, is_dotnet: bool, os: &str, arch: &str) -> Result<&GitHubAsset> {
        if self.assets.is_empty() {
            bail!("There are no assets available to search for.");
        }

        // Tokens are in order of preference, so try them one at a time.
        for token in editor_platform_tokens(os, arch) {
            let shape = Regex::new(&format!(
                r"(?i)^{ASSET_NAME_PREFIX}(?:{token})(?:\.exe)?(?P<hotfix>-\w+)?\.zip$"
            ))
            .context("Invalid editor asset pattern")?;

            // (asset, is_hotfix), in release order.
            let candidates: Vec<(&GitHubAsset, bool)> = self
                .assets
                .iter()
                .filter_map(|asset| {
                    let parts = shape.captures(&asset.name)?;
                    (parts.name("mono").is_some() == is_dotnet)
                        .then_some((asset, parts.name("hotfix").is_some()))
                })
                .collect();

            // A hotfix build is the same version with a fix applied, so it wins
            // over the plain archive when present. Currently, this only covers
            // 3.3.1-stable on Windows (`win64.exe-fix48822.zip`).
            if let Some((asset, _)) = candidates
                .iter()
                .find(|(_, hotfix)| *hotfix)
                .or(candidates.first())
            {
                return Ok(asset);
            }
        }

        bail!(
            "No matching Godot editor asset found for OS={os}, ARCH={arch}{}",
            if is_dotnet { " (.NET)" } else { "" }
        );
    }

    /// Find an asset by its exact file name. Used when the `asset_name` option is set.
    pub fn find_asset_by_name(&self, name: &str) -> Result<&GitHubAsset> {
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .with_context(|| {
                let archives = self
                    .assets
                    .iter()
                    .filter(|asset| asset.name.ends_with(".zip"))
                    .map(|asset| asset.name.as_str())
                    .collect::<Vec<_>>()
                    .join("\n  ");
                format!(
                    "Godot {} has no asset named '{name}'. Available archives:\n  {archives}",
                    self.version
                )
            })
    }

    fn from_json_struct(json: &GitHubReleaseJson) -> Result<Self> {
        let version =
            GodotVersion::new(&json.tag_name, false).context("Failed to parse Godot version")?;
        let assets = json
            .assets
            .iter()
            .map(|a| GitHubAsset {
                name: a.name.clone(),
                browser_download_url: a.browser_download_url.clone(),
                size: a.size,
            })
            .collect();
        Ok(GitHubRelease { version, assets })
    }
}

pub struct GitHubClient {
    config: Config,
    client: Client,
}

impl DownloadClient for GitHubClient {
    /// Returns a sorted list of all available Godot releases.
    /// If `force_refresh` is true, fetches the latest list from GitHub.
    /// Otherwise, uses a cached list if it exists and was modified less than 6 months ago.
    /// If `partial_fetch` is true, fetches only the latest 100 releases (1 page) from GitHub.
    async fn godot_releases(
        &self,
        force_refresh: bool,
        partial_fetch: bool,
    ) -> Result<Vec<GitHubRelease>> {
        let cache_file = self.config.cache_dir.join("releases_cache.json");

        if !force_refresh && self.is_cache_valid(&cache_file) {
            return self
                .load_cache(&cache_file)
                .context("Failed to load releases cache. Use `gdenv godot fetch` to refresh it.");
        }

        let cache_exists = cache_file.exists();
        let new_releases = self.fetch_releases_from_api(partial_fetch).await?;

        let mut all_releases = if cache_exists && partial_fetch {
            self.merge_with_cache(new_releases, &cache_file)?
        } else {
            new_releases
        };

        all_releases.sort();

        if let Err(e) = self.save_cache(&cache_file, &all_releases) {
            bail!("Failed to save releases cache: {}", e);
        }

        Ok(all_releases)
    }

    #[instrument(skip_all)]
    async fn download_asset(&self, asset: &GitHubAsset, path: &Path) -> Result<()> {
        let current_span = tracing::Span::current();
        current_span.pb_set_style(&progress_bar_style()?);
        current_span.pb_set_length(asset.size);
        current_span.pb_set_message(&format!("Downloading {}...", asset.name));
        current_span.pb_set_finish_message(&format!("Downloading {}... Complete!", asset.name));

        let mut response = self.client.get(&asset.browser_download_url).send().await?;

        if !response.status().is_success() {
            bail!("Download failed: {}", response.status());
        }

        // The download goes to `<path>.part`, which is moved into place once complete.
        let part_file_path = path.with_added_extension("part");
        let mut file = tokio::fs::File::create(&part_file_path).await?;
        let part_file = tempfile::TempPath::try_from_path(part_file_path)?;

        while let Some(chunk) = response.chunk().await? {
            file.write_all(&chunk).await?;
            current_span.pb_inc(chunk.len() as u64);
        }

        file.flush().await?;
        drop(file);
        part_file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

impl GitHubClient {
    pub fn new(config: Config) -> Self {
        let client = Client::builder()
            .user_agent("gdenv/0.1.0")
            .build()
            .expect("Failed to create HTTP client");
        Self { config, client }
    }

    pub fn cache_status_message(&self) -> String {
        let cache_file = self.config.cache_dir.join("releases_cache.json");

        if let Ok(metadata) = std::fs::metadata(cache_file)
            && let Ok(modified) = metadata.modified()
        {
            let datetime: DateTime<Utc> = modified.into();
            let local_time = datetime.with_timezone(&chrono::Local);

            let now = chrono::Local::now();
            let days_ago = now.signed_duration_since(local_time).num_days().max(0);

            format!(
                "{} {} {} {}",
                "GitHub release cache:".cyan(),
                "Last fetch:".dimmed(),
                format!("{days_ago}").green().bold(),
                "days ago.".dimmed(),
            )
        } else {
            format!(
                "{} {}",
                "GitHub release cache:".cyan(),
                "Cache is empty.".dimmed(),
            )
        }
    }

    #[instrument(skip_all)]
    async fn fetch_releases_from_api(&self, partial_fetch: bool) -> Result<Vec<GitHubRelease>> {
        let message = if partial_fetch {
            "Fetching first page of Godot releases from GitHub..."
        } else {
            "Fetching Godot releases from GitHub..."
        };
        let finish_message = if partial_fetch {
            "Fetching first page of Godot releases from GitHub... Done"
        } else {
            "Fetching Godot releases from GitHub... Done"
        };

        let current_span = tracing::Span::current();
        current_span.pb_set_style(&spinner_style("{msg} [Fetch count: {pos}]")?);
        current_span.pb_set_message(message);
        current_span.pb_set_finish_message(finish_message);

        let mut releases = Vec::new();
        let mut next_url = Some(
            "https://api.github.com/repos/godotengine/godot-builds/releases?per_page=100"
                .to_string(),
        );

        while let Some(url) = next_url {
            let response = self.client.get(&url).send().await?;

            if !response.status().is_success() {
                bail!("GitHub API request failed: {}", response.status());
            }

            let link_header = response
                .headers()
                .get("link")
                .and_then(|h| h.to_str().ok())
                .map(|s| s.to_string());

            let page_releases: Vec<GitHubReleaseJson> = response.json().await?;
            releases.extend(page_releases);

            current_span.pb_set_position(releases.len() as u64);

            if partial_fetch || releases.len() >= 1000 {
                break;
            }

            next_url = link_header.and_then(|h| self.parse_next_link(&h));
        }

        let mut all_releases = Vec::new();

        for json in releases {
            match GitHubRelease::from_json_struct(&json) {
                Ok(release) => {
                    // Add the standard version
                    all_releases.push(release.clone());

                    // Add the .NET version
                    let mut dotnet_release = release;
                    dotnet_release.version.is_dotnet = true;
                    all_releases.push(dotnet_release);
                }
                Err(e) => {
                    tracing::error!(
                        "Warn: Failed to parse release from GitHub API response; this release will be unavailable to download: {}, reason: {}",
                        json.tag_name,
                        e
                    );
                }
            }
        }

        Ok(all_releases)
    }

    fn parse_next_link(&self, link_header: &str) -> Option<String> {
        for part in link_header.split(',') {
            if part.contains("rel=\"next\"") {
                return part
                    .split(';')
                    .next()
                    .map(|s| s.trim().trim_matches(|c| c == '<' || c == '>').to_string());
            }
        }
        None
    }

    /// Merge the fetched releases with the cached ones, ensuring no duplicates
    fn merge_with_cache(
        &self,
        releases: Vec<GitHubRelease>,
        cache_file: &Path,
    ) -> Result<Vec<GitHubRelease>> {
        let mut all = releases;
        all.extend(
            self.load_cache(cache_file)
                .context("Failed to load releases cache for partial fetch.")?,
        );
        all.sort();
        all.dedup_by(|a, b| a.version == b.version);
        Ok(all)
    }

    /// A cache file is valid if it exists.
    fn is_cache_valid(&self, path: &Path) -> bool {
        path.exists()
    }

    pub fn is_cache_stale(&self) -> bool {
        let path = self.config.cache_dir.join("releases_cache.json");
        if !path.exists() {
            return false;
        }

        if let Ok(metadata) = std::fs::metadata(path)
            && let Ok(modified) = metadata.modified()
        {
            let now = std::time::SystemTime::now();
            if let Ok(duration) = now.duration_since(modified) {
                return duration.as_secs() >= CACHE_VALIDITY_DAYS * 24 * 60 * 60;
            }
        }
        false
    }

    fn load_cache(&self, path: &Path) -> Result<Vec<GitHubRelease>> {
        let content = std::fs::read_to_string(path)?;
        let mut releases: Vec<GitHubRelease> = serde_json::from_str(&content)?;
        releases.sort();

        Ok(releases)
    }

    fn save_cache(&self, path: &Path, releases: &[GitHubRelease]) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(releases)?;
        std::fs::write(path, content)?;
        Ok(())
    }
}

impl Ord for GitHubRelease {
    fn cmp(&self, other: &Self) -> Ordering {
        self.version.cmp(&other.version)
    }
}

impl PartialOrd for GitHubRelease {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;
    use anyhow::Result;

    #[tokio::test]
    async fn test_finished_download_is_saved_under_the_asset_name() -> Result<()> {
        let (result, output_dir) =
            download_from("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfull").await?;
        result?;
        assert_eq!(file_names(output_dir.path())?, ["asset.zip"]);
        Ok(())
    }

    #[tokio::test]
    async fn test_interrupted_download_leaves_no_file() -> Result<()> {
        // Promises more bytes than it sends.
        let (result, output_dir) =
            download_from("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial").await?;
        assert!(result.is_err());
        assert!(file_names(output_dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn test_find_godot_asset() -> Result<()> {
        // Create a mock release with various assets for all platforms
        let assets = vec![
            // Debug symbol archives listed first must never be selected.
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_win64.exe.debugsymbols.zip".to_string(),
                browser_download_url: "https://example.com/win64-debug".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_linux.x86_64.debugsymbols.zip".to_string(),
                browser_download_url: "https://example.com/linux64-debug".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_linux.x86_64.zip".to_string(),
                browser_download_url: "https://example.com/linux64".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_linux.arm32.zip".to_string(),
                browser_download_url: "https://example.com/arm32".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_mono_linux_x86_64.zip".to_string(),
                browser_download_url: "https://example.com/mono-linux".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_win64.exe.zip".to_string(),
                browser_download_url: "https://example.com/win64".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_mono_win64.exe.zip".to_string(),
                browser_download_url: "https://example.com/mono-win".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_macos.universal.zip".to_string(),
                browser_download_url: "https://example.com/macos".to_string(),
                size: 1000,
            },
            GitHubAssetJson {
                name: "Godot_v4.2.1-stable_mono_macos.universal.zip".to_string(),
                browser_download_url: "https://example.com/mono-macos".to_string(),
                size: 1000,
            },
        ];

        let release = GitHubRelease::from_json_struct(&GitHubReleaseJson {
            tag_name: "4.2.1-stable".to_string(),
            assets,
        })?;

        // Fixed platforms rather than the host's: the assets above cover only these,
        // so the test would fail on, e.g., an aarch64 Linux CI runner.
        for (os, arch) in [
            ("linux", "x86_64"),
            ("windows", "x86_64"),
            ("macos", "aarch64"),
        ] {
            // Test finding regular asset
            let asset = release.find_godot_asset(false, os, arch)?;
            assert!(asset.name.to_lowercase().contains("godot"));
            assert!(!asset.name.to_lowercase().contains("mono"));
            assert!(!asset.name.to_lowercase().contains("debugsymbols"));

            // Test finding .NET asset
            let dotnet_asset = release.find_godot_asset(true, os, arch)?;
            assert!(dotnet_asset.name.to_lowercase().contains("mono"));
        }
        Ok(())
    }

    #[test]
    fn test_find_asset_by_name() -> Result<()> {
        let asset = |name: &str| GitHubAssetJson {
            name: name.to_string(),
            browser_download_url: format!("https://example.com/{name}"),
            size: 1000,
        };
        let release = GitHubRelease::from_json_struct(&GitHubReleaseJson {
            tag_name: "4.8-rc2".to_string(),
            assets: vec![
                asset("Godot_v4.8-rc2_win64.exe.zip"),
                asset("Godot_v4.8-rc2_win64.exe.debugsymbols.zip"),
                asset("Godot_v4.8-rc2_export_templates.tpz"),
            ],
        })?;

        // Any asset can be requested by name, even ones automatic selection never picks.
        let asset = release.find_asset_by_name("Godot_v4.8-rc2_win64.exe.debugsymbols.zip")?;
        assert_eq!(asset.name, "Godot_v4.8-rc2_win64.exe.debugsymbols.zip");

        // A near miss is an error that lists the archives to choose from.
        let error = release
            .find_asset_by_name("Godot_v4.8-rc2_win64.zip")
            .unwrap_err()
            .to_string();
        assert!(error.contains("no asset named 'Godot_v4.8-rc2_win64.zip'"));
        assert!(error.contains("Godot_v4.8-rc2_win64.exe.zip"));
        assert!(!error.contains("export_templates"));
        Ok(())
    }

    #[test]
    fn test_find_godot_asset_prefers_hotfix_build() -> Result<()> {
        let asset = |name: &str| GitHubAssetJson {
            name: name.to_string(),
            browser_download_url: format!("https://example.com/{name}"),
            size: 1000,
        };
        // Both orders, so the choice can't depend on the order GitHub lists assets in.
        let plain = "Godot_v3.3.1-stable_win64.exe.zip";
        let hotfix = "Godot_v3.3.1-stable_win64.exe-fix48822.zip";
        for names in [[plain, hotfix], [hotfix, plain]] {
            let release = GitHubRelease::from_json_struct(&GitHubReleaseJson {
                tag_name: "3.3.1-stable".to_string(),
                assets: names.into_iter().map(asset).collect(),
            })?;
            assert_eq!(
                release.find_godot_asset(false, "windows", "x86_64")?.name,
                hotfix
            );
        }
        Ok(())
    }

    #[test]
    fn test_version_sorting() -> Result<()> {
        let v1 = GodotVersion::new("3.5.3-stable", false)?;
        let v2 = GodotVersion::new("4.0-alpha1", false)?;
        let v3 = GodotVersion::new("4.0-beta1", false)?;
        let v4 = GodotVersion::new("4.0-rc1", false)?;
        let v5 = GodotVersion::new("4.0-stable", false)?;
        let v6 = GodotVersion::new("4.1-stable", false)?;
        let v7 = GodotVersion::new("4.2-dev1", false)?;
        let v8 = GodotVersion::new("4.2", false)?;

        assert!(v1 < v2);
        assert!(v2 < v3);
        assert!(v3 < v4);
        assert!(v4 < v5);
        assert!(v5 < v6);
        assert!(v7 > v6);
        assert!(v8 > v7);

        let mut versions = vec![
            v6.clone(),
            v1.clone(),
            v5.clone(),
            v3.clone(),
            v2.clone(),
            v4.clone(),
            v7.clone(),
            v8.clone(),
        ];
        versions.sort();

        assert_eq!(versions, vec![v1, v2, v3, v4, v5, v6, v7, v8]);
        Ok(())
    }

    #[test]
    fn test_dedup_bug_repro() -> Result<()> {
        let v_normal = GodotVersion::new("4.2.1", false)?;
        let v_dotnet = GodotVersion::new("4.2.1", true)?;

        let r1 = GitHubRelease {
            version: v_normal.clone(),
            assets: vec![],
        };
        let r2 = GitHubRelease {
            version: v_dotnet.clone(),
            assets: vec![],
        };
        let r3 = GitHubRelease {
            version: v_normal.clone(),
            assets: vec![],
        };

        let mut releases = vec![r1, r2, r3];
        releases.sort();

        // If bug exists, releases might be [r1, r2, r3] because all are "equal" in cmp
        // and sort is stable. dedup_by only checks neighbors.
        releases.dedup_by(|a, b| a.version == b.version);

        // We expect r1 and r3 to be deduped, leaving 2 releases (normal and dotnet)
        assert_eq!(
            releases.len(),
            2,
            "Duplicate normal releases were not deduped!"
        );
        Ok(())
    }
}

#[cfg(test)]
mod test_helpers {
    use super::*;
    use regex::Regex;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    pub const FIXTURE: &str = include_str!("test_helpers/release_assets.txt");

    /// The recorded pick for one platform: `None` means no asset is expected.
    pub struct Expectation {
        pub os: String,
        pub arch: String,
        pub standard: Option<String>,
        pub dotnet: Option<String>,
    }

    pub struct FixtureRelease {
        pub tag: String,
        pub names: Vec<String>,
        pub expected: Vec<Expectation>,
    }

    /// A block of the fixture file, with `{tag}` placeholders still in place.
    pub struct RawBlock<'a> {
        pub tags: Vec<&'a str>,
        pub templates: Vec<&'a str>,
        pub expectations: Vec<&'a str>,
    }

    pub fn raw_blocks(fixture: &str) -> Vec<RawBlock<'_>> {
        fixture
            .split("\n@ ")
            .skip(1)
            .map(|block| {
                let (tags, rest) = block.split_once('\n').unwrap_or((block, ""));
                let lines: Vec<&str> = rest
                    .lines()
                    .map(str::trim_end)
                    .filter(|line| !line.is_empty())
                    .collect();
                RawBlock {
                    tags: tags.trim().split(',').collect(),
                    templates: lines
                        .iter()
                        .copied()
                        .filter(|line| !line.starts_with("> "))
                        .collect(),
                    expectations: lines
                        .iter()
                        .filter_map(|line| line.strip_prefix("> "))
                        .collect(),
                }
            })
            .collect()
    }

    pub fn parse_expectation(line: &str, tag: &str) -> Expectation {
        let (platform, picks) = line.split_once(": ").expect("expectation needs ': '");
        let (os, arch) = platform.split_once('/').expect("platform needs 'os/arch'");
        let (standard, dotnet) = picks.split_once(" | ").expect("picks need ' | '");
        let name = |template: &str| (template != "-").then(|| template.replace("{tag}", tag));
        Expectation {
            os: os.to_string(),
            arch: arch.to_string(),
            standard: name(standard),
            dotnet: name(dotnet),
        }
    }

    pub fn load_fixture() -> Vec<FixtureRelease> {
        raw_blocks(FIXTURE)
            .into_iter()
            .flat_map(|block| {
                block
                    .tags
                    .iter()
                    .map(|&tag| FixtureRelease {
                        tag: tag.to_string(),
                        names: block
                            .templates
                            .iter()
                            .map(|template| template.replace("{tag}", tag))
                            .collect(),
                        expected: block
                            .expectations
                            .iter()
                            .map(|line| parse_expectation(line, tag))
                            .collect(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn release_from(tag: &str, names: &[String]) -> Option<GitHubRelease> {
        Some(GitHubRelease {
            version: GodotVersion::new(tag, false).ok()?,
            assets: names
                .iter()
                .map(|name| GitHubAsset {
                    name: name.clone(),
                    browser_download_url: format!("https://example.com/{name}"),
                    size: 1,
                })
                .collect(),
        })
    }

    /// Prints which asset `find_godot_asset` would download for every release,
    /// with the release's version shown as `<ver>` so the names line up.
    pub fn print_picks(os: &str, arch: &str) {
        // The version in an asset name can differ from the release tag
        // (e.g. tag `3.2-alpha0-unofficial`, assets `Godot_v3.2-alpha0_*`).
        let version_in_name = Regex::new(r"^Godot_v[^_]+").unwrap();
        let pick = |release: &GitHubRelease, is_dotnet| {
            release.find_godot_asset(is_dotnet, os, arch).map_or_else(
                |_| "-- none --".to_string(),
                |asset| {
                    version_in_name
                        .replace(&asset.name, "Godot_v<ver>")
                        .into_owned()
                },
            )
        };

        // Newest first, using gdenv's own version ordering.
        let mut releases: Vec<_> = load_fixture()
            .into_iter()
            .filter_map(|fixture| Some((release_from(&fixture.tag, &fixture.names)?, fixture.tag)))
            .collect();
        releases.sort_by(|(a, _), (b, _)| b.version.cmp(&a.version));

        let rows: Vec<(&str, String, String)> = releases
            .iter()
            .map(|(release, tag)| (tag.as_str(), pick(release, false), pick(release, true)))
            .collect();
        // Runs of 2+ releases with identical picks become one `newest..oldest` row.
        let entries: Vec<(String, &str, &str)> = rows
            .chunk_by(|a, b| a.1 == b.1 && a.2 == b.2)
            .flat_map(|run| match run {
                [first, .., last] if run.len() >= 2 => {
                    vec![(format!("{}..{}", first.0, last.0), &*first.1, &*first.2)]
                }
                _ => run
                    .iter()
                    .map(|(tag, standard, dotnet)| (tag.to_string(), &**standard, &**dotnet))
                    .collect(),
            })
            .collect();

        let label_width = entries.iter().map(|e| e.0.len()).max().unwrap_or(0) + 2;
        let standard_width = entries.iter().map(|e| e.1.len()).max().unwrap_or(0) + 2;
        let body: String = entries
            .iter()
            .map(|(label, standard, dotnet)| {
                format!(
                    "{label:<label_width$}{standard:<standard_width$}{dotnet}
"
                )
            })
            .collect();

        println!(
            "
#### {os}/{arch} ####
{:<label_width$}{:<standard_width$}.NET
{body}",
            "release", "standard"
        );
    }

    /// Downloads from a local server that answers once with `response` and
    /// hangs up, into an empty directory.
    pub async fn download_from(response: &'static str) -> Result<(Result<()>, tempfile::TempDir)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let asset = GitHubAsset {
            name: "asset.zip".to_string(),
            browser_download_url: format!("http://{}/asset.zip", listener.local_addr()?),
            size: 100,
        };
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let _ = stream.read(&mut [0; 1024])?;
            stream.write_all(response.as_bytes())
        });

        let data_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let client = GitHubClient::new(Config::setup(Some(data_dir.path()))?);
        let output_dir = tempfile::Builder::new().prefix("gdenv-test").tempdir()?;
        let result = client
            .download_asset(&asset, &output_dir.path().join(&asset.name))
            .await;
        server.join().expect("server thread panicked")?;
        Ok((result, output_dir))
    }

    pub fn file_names(dir: &Path) -> Result<Vec<String>> {
        std::fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    }
}

/// Runs `find_godot_asset` against the asset lists of every real release in
/// `godotengine/godot-builds` and compares the result with the picks recorded in
/// `test_helpers/release_assets.txt`.
///
/// Fixture format: a block starts with `@ <tag>,<tag>,...` (releases with identical
/// assets share a block), followed by one asset name per line (`{tag}` stands in for
/// the release tag), followed by one expectation line per platform:
/// `> <os>/<arch>: <standard asset or -> | <.NET asset or ->`.
#[cfg(test)]
mod real_release_asset_tests {
    use super::test_helpers::*;

    const FIXTURE_PATH: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/test_helpers/release_assets.txt"
    );

    const PLATFORMS: &[(&str, &str)] = &[
        ("windows", "x86_64"),
        ("windows", "x86"),
        ("windows", "aarch64"),
        ("linux", "x86_64"),
        ("linux", "x86"),
        ("linux", "aarch64"),
        ("linux", "arm"),
        ("macos", "aarch64"),
        ("macos", "x86_64"),
    ];

    #[test]
    fn picks_match_recorded_expectations_for_every_real_release() {
        let releases = load_fixture();
        assert!(releases.len() > 300, "fixture should hold every release");

        let mismatches: Vec<String> = releases
            .iter()
            .flat_map(|fixture| {
                let Some(release) = release_from(&fixture.tag, &fixture.names) else {
                    return vec![format!("{}: unparseable tag", fixture.tag)];
                };
                let missing = PLATFORMS
                    .iter()
                    .filter(|(os, arch)| {
                        !fixture.expected.iter().any(|e| e.os == *os && e.arch == *arch)
                    })
                    .map(|(os, arch)| format!("{}: no expectation for {os}/{arch}", fixture.tag));
                let wrong = fixture.expected.iter().flat_map(|e| {
                    [(false, &e.standard), (true, &e.dotnet)]
                        .into_iter()
                        .filter_map(|(is_dotnet, expected)| {
                            let picked = release.find_godot_asset(is_dotnet, &e.os, &e.arch);
                            let picked = picked.ok().map(|asset| asset.name.as_str());
                            (picked != expected.as_deref()).then(|| {
                                format!(
                                    "{} {}/{} dotnet={is_dotnet}: expected {expected:?}, got {picked:?}",
                                    fixture.tag, e.os, e.arch
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                });
                missing.chain(wrong).collect()
            })
            .collect();

        assert!(
            mismatches.is_empty(),
            "{} mismatches (first 30 shown). If the change is intended, review it and run \
             `cargo test -p gdenv-lib update_expected_picks -- --ignored`:\n{}",
            mismatches.len(),
            mismatches
                .iter()
                .take(30)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// Rewrites the expectation lines in the fixture file from what
    /// `find_godot_asset` currently picks. Review the resulting diff before
    /// committing it: that review is what makes the recorded picks trustworthy.
    #[test]
    #[ignore = "rewrites test_helpers/release_assets.txt; run manually"]
    fn update_expected_picks() {
        let header: String = FIXTURE
            .lines()
            .take_while(|line| line.starts_with('#'))
            .map(|line| format!("{line}\n"))
            .collect();

        let blocks: String = raw_blocks(FIXTURE)
            .iter()
            .map(|block| {
                let tag = block.tags[0];
                let names: Vec<String> = block
                    .templates
                    .iter()
                    .map(|template| template.replace("{tag}", tag))
                    .collect();
                let release = release_from(tag, &names).expect("fixture tag should parse");
                let template_of = |is_dotnet: bool, os: &str, arch: &str| {
                    release
                        .find_godot_asset(is_dotnet, os, arch)
                        .ok()
                        .and_then(|asset| names.iter().position(|name| *name == asset.name))
                        .map_or("-", |index| block.templates[index])
                };
                let expectations: String = PLATFORMS
                    .iter()
                    .map(|(os, arch)| {
                        format!(
                            "> {os}/{arch}: {} | {}\n",
                            template_of(false, os, arch),
                            template_of(true, os, arch)
                        )
                    })
                    .collect();
                format!(
                    "@ {}\n{}\n{expectations}",
                    block.tags.join(","),
                    block.templates.join("\n")
                )
            })
            .collect();

        std::fs::write(FIXTURE_PATH, format!("{header}{blocks}")).unwrap();
    }

    /// Manual helper: prints the picks for every platform in one run.
    /// `cargo test -p gdenv-lib show_picks_all -- --ignored --nocapture`
    #[test]
    #[ignore = "manual helper; run with --ignored --nocapture"]
    fn show_picks_all() {
        PLATFORMS.chunk_by(|a, b| a.0 == b.0).for_each(|platforms| {
            println!(
                "
{}
#### {}",
                "#".repeat(80),
                platforms[0].0
            );
            platforms
                .iter()
                .for_each(|&(os, arch)| print_picks(os, arch));
        });
    }

    /// Manual helpers, one per platform. Run e.g.:
    /// `cargo test -p gdenv-lib show_picks_windows_x86_64 -- --ignored --nocapture`
    /// or all of them with `show_picks_`.
    macro_rules! show_picks {
        ($($name:ident: $os:literal, $arch:literal;)*) => {
            $(
                #[test]
                #[ignore = "manual helper; run with --ignored --nocapture"]
                fn $name() {
                    print_picks($os, $arch);
                }
            )*
        };
    }

    show_picks! {
        show_picks_windows_x86_64: "windows", "x86_64";
        show_picks_windows_x86: "windows", "x86";
        show_picks_windows_aarch64: "windows", "aarch64";
        show_picks_linux_x86_64: "linux", "x86_64";
        show_picks_linux_x86: "linux", "x86";
        show_picks_linux_aarch64: "linux", "aarch64";
        show_picks_linux_arm: "linux", "arm";
        show_picks_macos_x86_64: "macos", "x86_64";
        show_picks_macos_aarch64: "macos", "aarch64";
    }
}
