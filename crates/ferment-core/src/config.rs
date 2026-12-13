//! Paths and platform facts, resolved once per process from the environment.
//!
//! Every path matches Homebrew's defaults so ferment and `brew` share one
//! Cellar, one Caskroom, one download cache, and one API cache.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Macos,
    Linux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    Arm64,
    X86_64,
}

/// The running platform. `macos_version` is `(major, minor)`.
#[derive(Debug, Clone)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
    pub macos_version: Option<(u32, u32)>,
}

/// macOS major versions and the codename Homebrew uses in bottle tags.
/// Newest first, so the first entry at or below the running version wins.
pub const MACOS_CODENAMES: [(u32, &str); 9] = [
    (27, "golden_gate"),
    (26, "tahoe"),
    (15, "sequoia"),
    (14, "sonoma"),
    (13, "ventura"),
    (12, "monterey"),
    (11, "big_sur"),
    (10, "catalina"),
    (9, "mojave"),
];

impl Platform {
    pub fn detect() -> Platform {
        let os = if cfg!(target_os = "macos") { Os::Macos } else { Os::Linux };
        let arch = if cfg!(target_arch = "aarch64") { Arch::Arm64 } else { Arch::X86_64 };
        let macos_version = if os == Os::Macos { macos_product_version() } else { None };
        Platform { os, arch, macos_version }
    }

    pub fn is_macos(&self) -> bool {
        self.os == Os::Macos
    }

    /// The macOS codename for the running version, such as `sequoia`.
    pub fn macos_codename(&self) -> Option<&'static str> {
        let (major, minor) = self.macos_version?;
        // macOS 10.x releases are numbered by minor version.
        let key = if major == 10 { minor.saturating_sub(5) } else { major };
        MACOS_CODENAMES
            .iter()
            .find(|(version, _)| *version <= key)
            .map(|(_, name)| *name)
    }

    /// The bottle tag, such as `arm64_sequoia`, `sonoma`, or `x86_64_linux`.
    pub fn bottle_tag(&self) -> String {
        if let Ok(tag) = std::env::var("FERMENT_BOTTLE_TAG")
            && !tag.is_empty()
        {
            return tag;
        }
        match self.os {
            Os::Linux => match self.arch {
                Arch::Arm64 => "arm64_linux".to_owned(),
                Arch::X86_64 => "x86_64_linux".to_owned(),
            },
            Os::Macos => {
                let name = self.macos_codename().unwrap_or("sequoia");
                match self.arch {
                    Arch::Arm64 => format!("arm64_{name}"),
                    Arch::X86_64 => name.to_owned(),
                }
            }
        }
    }

    pub fn arch_name(&self) -> &'static str {
        match self.arch {
            Arch::Arm64 => "arm64",
            Arch::X86_64 => "x86_64",
        }
    }
}

/// Read `ProductVersion` from the system version property list without
/// spawning `sw_vers`.
fn macos_product_version() -> Option<(u32, u32)> {
    let text = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").ok()?;
    let key = text.find("<key>ProductVersion</key>")?;
    let rest = &text[key..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")? + start;
    let mut parts = rest[start..end].split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// Every directory ferment reads or writes.
#[derive(Debug, Clone)]
pub struct Paths {
    pub prefix: PathBuf,
    pub repository: PathBuf,
    pub cellar: PathBuf,
    pub caskroom: PathBuf,
    pub cache: PathBuf,
    pub logs: PathBuf,
    pub temp: PathBuf,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn home() -> PathBuf {
    env_path("HOME").unwrap_or_else(|| PathBuf::from("/"))
}

impl Paths {
    pub fn default_prefix(platform: &Platform) -> PathBuf {
        match (platform.os, platform.arch) {
            (Os::Macos, Arch::Arm64) => PathBuf::from("/opt/homebrew"),
            (Os::Macos, Arch::X86_64) => PathBuf::from("/usr/local"),
            (Os::Linux, _) => PathBuf::from("/home/linuxbrew/.linuxbrew"),
        }
    }

    /// Resolve paths from `FERMENT_PREFIX`, then `HOMEBREW_PREFIX`, then the
    /// platform default. The other locations follow the same Homebrew rules.
    pub fn from_env(platform: &Platform) -> Paths {
        let prefix = env_path("FERMENT_PREFIX")
            .or_else(|| env_path("HOMEBREW_PREFIX"))
            .unwrap_or_else(|| Paths::default_prefix(platform));
        let repository = env_path("HOMEBREW_REPOSITORY").unwrap_or_else(|| {
            // Intel macOS keeps the repository in /usr/local/Homebrew.
            if prefix == Path::new("/usr/local") {
                prefix.join("Homebrew")
            } else {
                prefix.clone()
            }
        });
        let cellar = env_path("HOMEBREW_CELLAR").unwrap_or_else(|| prefix.join("Cellar"));
        let caskroom = prefix.join("Caskroom");
        let cache = env_path("HOMEBREW_CACHE").unwrap_or_else(|| match platform.os {
            Os::Macos => home().join("Library/Caches/Homebrew"),
            Os::Linux => env_path("XDG_CACHE_HOME")
                .unwrap_or_else(|| home().join(".cache"))
                .join("Homebrew"),
        });
        let logs = env_path("HOMEBREW_LOGS").unwrap_or_else(|| match platform.os {
            Os::Macos => home().join("Library/Logs/Homebrew"),
            Os::Linux => cache.join("Logs"),
        });
        let temp = env_path("HOMEBREW_TEMP").unwrap_or_else(|| match platform.os {
            Os::Macos => PathBuf::from("/private/tmp"),
            // Homebrew prefers /var/tmp on Linux because /tmp is often a small tmpfs.
            Os::Linux if Path::new("/var/tmp").is_dir() => PathBuf::from("/var/tmp"),
            Os::Linux => PathBuf::from("/tmp"),
        });
        Paths { prefix, repository, cellar, caskroom, cache, logs, temp }
    }

    pub fn opt(&self) -> PathBuf {
        self.prefix.join("opt")
    }

    pub fn linked(&self) -> PathBuf {
        self.prefix.join("var/homebrew/linked")
    }

    pub fn pinned(&self) -> PathBuf {
        self.prefix.join("var/homebrew/pinned")
    }

    pub fn taps(&self) -> PathBuf {
        self.repository.join("Library/Taps")
    }

    pub fn api_cache(&self) -> PathBuf {
        self.cache.join("api")
    }

    pub fn downloads(&self) -> PathBuf {
        self.cache.join("downloads")
    }

    pub fn locks(&self) -> PathBuf {
        self.prefix.join("var/homebrew/locks")
    }
}

/// Paths and platform together; built once in `main`.
#[derive(Debug, Clone)]
pub struct Config {
    pub platform: Platform,
    pub paths: Paths,
}

impl Config {
    pub fn from_env() -> Config {
        let platform = Platform::detect();
        let paths = Paths::from_env(&platform);
        Config { platform, paths }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottle_tag_maps_macos_versions_to_codenames() {
        let platform = Platform { os: Os::Macos, arch: Arch::Arm64, macos_version: Some((27, 0)) };
        assert_eq!(platform.macos_codename(), Some("golden_gate"));
        let platform = Platform { os: Os::Macos, arch: Arch::X86_64, macos_version: Some((14, 6)) };
        assert_eq!(platform.macos_codename(), Some("sonoma"));
        let platform = Platform { os: Os::Macos, arch: Arch::X86_64, macos_version: Some((10, 15)) };
        assert_eq!(platform.macos_codename(), Some("catalina"));
    }
}
