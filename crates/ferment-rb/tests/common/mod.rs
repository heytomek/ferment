//! Helpers shared by the integration tests.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferment_rb::{Arch, Host, InstallContext, Os};

pub fn mac_arm() -> Host {
    Host {
        os: Os::Macos,
        arch: Arch::Arm64,
        macos_version: Some((15, 0)),
        avx2: false,
        rosetta: false,
    }
}

pub fn mac_intel() -> Host {
    Host {
        os: Os::Macos,
        arch: Arch::X86_64,
        macos_version: Some((14, 0)),
        avx2: true,
        rosetta: false,
    }
}

pub fn linux_x86() -> Host {
    Host {
        os: Os::Linux,
        arch: Arch::X86_64,
        macos_version: None,
        avx2: true,
        rosetta: false,
    }
}

pub fn fixture(path: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// A directory under the system temp dir that is removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ferment-rb-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `<root>/prefix` as HOMEBREW_PREFIX, its `Cellar/<name>/<version>` keg and
/// `<root>/build` as the build directory, all created.
pub fn install_context(root: &Path, name: &str, version: &str) -> InstallContext {
    let prefix = root.join("prefix");
    let cellar = prefix.join("Cellar");
    let keg = cellar.join(name).join(version);
    let build = root.join("build");
    fs::create_dir_all(&keg).unwrap();
    fs::create_dir_all(&build).unwrap();
    InstallContext {
        name: name.to_string(),
        version: version.to_string(),
        keg,
        homebrew_prefix: prefix,
        cellar,
        build_dir: build,
        env: Vec::new(),
        verbose: false,
        prebuilt_only: false,
        clean_env: false,
        resources: Vec::new(),
    }
}

/// An executable shell script that prints a fake completion script, so
/// formulae that run their own binary during install can be exercised.
pub fn write_script(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(
        path,
        "#!/bin/sh\n# Exec=cww-app\necho \"# completion: $*\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
