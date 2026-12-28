//! The user's config directory (`~/.config/shojiwm`): made from the default
//! config when there is none, and kept usable for editors.
//!
//! Nothing the user has is ever overwritten. The runtime reads the SDK from its
//! own directory, so the files besides `src/` only serve editors and `tsc`.

use std::{
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};

/// The config's entry point, from the config directory.
pub const ENTRY: &str = "src/index.tsx";

/// Where the SDK is, from the runtime's directory.
const SDK: &str = "packages/shoji_wm";

/// The default config has these too, but written for the source tree.
const PACKAGE_JSON: &str = r#"{
  "name": "shojiwm-user-config",
  "private": true,
  "type": "module",
  "dependencies": {
    "shoji_wm": "file:./node_modules/shoji_wm"
  }
}
"#;
const TSCONFIG_JSON: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "jsx": "react-jsx",
    "jsxImportSource": "shoji_wm",
    "strict": true,
    "verbatimModuleSyntax": true,
    "noEmit": true
  }
}
"#;

/// The default config installed next to `runtime_dir`: `<prefix>/lib/shojiwm` has it in
/// `<prefix>/share/shojiwm/default-config`.
fn default_config_dir(runtime_dir: &Path) -> Option<PathBuf> {
    // Not `..`: `<prefix>/lib/shojiwm` may be a link to somewhere else.
    let prefix = runtime_dir.parent()?.parent()?;
    Some(prefix.join("share/shojiwm/default-config"))
}

/// Copy the default config to `config_dir` unless it has an entry point. Says whether it did.
pub fn create_if_missing(config_dir: &Path, runtime_dir: &Path) -> io::Result<bool> {
    let entry = config_dir.join(ENTRY);
    if is_taken(&entry)? {
        return Ok(false);
    }
    let default_config = default_config_dir(runtime_dir)
        .filter(|dir| dir.join(ENTRY).is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no default config is installed for {}",
                    runtime_dir.display()
                ),
            )
        })?;
    copy_missing(&default_config, config_dir, Path::new(""))?;
    // Last: until it is there, the next start completes an interrupted copy.
    copy_file(&default_config.join(ENTRY), &entry)?;
    Ok(true)
}

/// Let editors and `tsc` find the SDK of the installed version.
pub fn update_editor_support(config_dir: &Path, runtime_dir: &Path) -> io::Result<()> {
    for (name, contents) in [
        ("package.json", PACKAGE_JSON),
        ("tsconfig.json", TSCONFIG_JSON),
    ] {
        let path = config_dir.join(name);
        if !is_taken(&path)? {
            write_new(&path, contents.as_bytes(), 0o644)?;
        }
    }
    link_sdk(
        &config_dir.join("node_modules/shoji_wm"),
        &runtime_dir.join(SDK),
    )
}

/// Point `link` at `sdk`, unless the user put something of their own there.
fn link_sdk(link: &Path, sdk: &Path) -> io::Result<()> {
    match fs::read_link(link) {
        Ok(target) if target == sdk => return Ok(()),
        // Another version of ShojiWM's, or one that is gone (the Nix store's garbage collection).
        Ok(target) if target.ends_with(Path::new("lib/shojiwm").join(SDK)) || !link.exists() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        // Not a link.
        Err(_) if link.exists() => return Ok(()),
        Err(error) => return Err(error),
    }
    let new = beside(link);
    prepare_place(&new)?;
    symlink(sdk, &new)?;
    fs::rename(&new, link)
}

/// Copy what `to` does not have yet, except the entry point and the files made here.
fn copy_missing(from: &Path, to: &Path, relative: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from.join(relative))? {
        let relative = relative.join(entry?.file_name());
        if ["package.json", "tsconfig.json", ENTRY]
            .iter()
            .any(|skipped| relative == Path::new(skipped))
        {
            continue;
        }
        let source = from.join(&relative);
        if source.is_dir() {
            copy_missing(from, to, &relative)?;
        } else if !is_taken(&to.join(&relative))? {
            copy_file(&source, &to.join(&relative))?;
        }
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    let mode = fs::metadata(from)?.permissions().mode();
    // The Nix store's files are read-only; a config is there to be edited.
    write_new(to, &fs::read(from)?, (mode & 0o755) | 0o200)
}

/// Write all of `path` or nothing, so that an interrupted start leaves no half file behind.
fn write_new(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let new = beside(path);
    prepare_place(&new)?;
    fs::write(&new, contents)?;
    fs::set_permissions(&new, fs::Permissions::from_mode(mode))?;
    fs::rename(&new, path)
}

/// A temporary name in the same directory as `path`.
fn beside(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.shojiwm-new"))
}

/// Make the directory of the temporary `path`, and remove what an interrupted start left there.
fn prepare_place(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Whether `path` is there, be it as a link that leads nowhere.
fn is_taken(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<root>/prefix` with an installed ShojiWM and `<root>/config` for the user.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("shojiwm-user-config-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let fixture = Self { root };
            fixture.install("prefix");
            fixture
        }

        fn install(&self, prefix: &str) {
            let prefix = self.root.join(prefix);
            fs::create_dir_all(prefix.join("lib/shojiwm").join(SDK)).unwrap();
            let default_config = prefix.join("share/shojiwm/default-config");
            fs::create_dir_all(default_config.join("src/md3e")).unwrap();
            for (name, contents, mode) in [
                ("package.json", "source tree", 0o444),
                ("tsconfig.json", "source tree", 0o444),
                ("preview.sh", "#!/bin/sh", 0o555),
                ("src/index.tsx", "default index", 0o444),
                ("src/md3e/theme.ts", "default theme", 0o444),
            ] {
                let path = default_config.join(name);
                fs::write(&path, contents).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
        }

        fn runtime(&self, prefix: &str) -> PathBuf {
            self.root.join(prefix).join("lib/shojiwm")
        }

        fn config(&self) -> PathBuf {
            self.root.join("config/shojiwm")
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.config().join(name)).unwrap()
        }

        fn write(&self, name: &str, contents: &str) {
            let path = self.config().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        fn sdk_link(&self) -> PathBuf {
            fs::read_link(self.config().join("node_modules/shoji_wm")).unwrap()
        }

        fn mode(&self, name: &str) -> u32 {
            let metadata = fs::metadata(self.config().join(name)).unwrap();
            metadata.permissions().mode() & 0o777
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn creates_a_config_that_can_be_edited() {
        let fixture = Fixture::new("create");
        let runtime = fixture.runtime("prefix");
        assert!(create_if_missing(&fixture.config(), &runtime).unwrap());
        update_editor_support(&fixture.config(), &runtime).unwrap();

        assert_eq!(fixture.read("src/index.tsx"), "default index");
        assert_eq!(fixture.read("src/md3e/theme.ts"), "default theme");
        assert_eq!(fixture.mode("src/index.tsx"), 0o644);
        assert_eq!(fixture.mode("preview.sh"), 0o755);
        assert_eq!(fixture.read("package.json"), PACKAGE_JSON);
        assert_eq!(fixture.read("tsconfig.json"), TSCONFIG_JSON);
        assert_eq!(fixture.sdk_link(), runtime.join(SDK));
        // No temporary files left.
        let names: Vec<_> = fs::read_dir(fixture.config().join("src"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(names.is_empty(), "{names:?}");
    }

    #[test]
    fn keeps_what_the_user_has() {
        let fixture = Fixture::new("keep");
        let runtime = fixture.runtime("prefix");
        fixture.write("src/index.tsx", "mine");
        fixture.write("tsconfig.json", "mine");
        assert!(!create_if_missing(&fixture.config(), &runtime).unwrap());
        update_editor_support(&fixture.config(), &runtime).unwrap();

        assert_eq!(fixture.read("src/index.tsx"), "mine");
        assert_eq!(fixture.read("tsconfig.json"), "mine");
        // An existing config gets no files it did not have.
        assert!(!fixture.config().join("src/md3e").exists());
    }

    #[test]
    fn completes_an_interrupted_copy_without_overwriting() {
        let fixture = Fixture::new("complete");
        fixture.write("src/md3e/theme.ts", "mine");
        fixture.write("src/.index.tsx.shojiwm-new", "half");
        assert!(create_if_missing(&fixture.config(), &fixture.runtime("prefix")).unwrap());

        assert_eq!(fixture.read("src/index.tsx"), "default index");
        assert_eq!(fixture.read("src/md3e/theme.ts"), "mine");
        assert!(!fixture.config().join("src/.index.tsx.shojiwm-new").exists());
    }

    #[test]
    fn a_dangling_entry_point_is_the_users() {
        let fixture = Fixture::new("dangling");
        fs::create_dir_all(fixture.config().join("src")).unwrap();
        symlink("/nonexistent", fixture.config().join(ENTRY)).unwrap();
        assert!(!create_if_missing(&fixture.config(), &fixture.runtime("prefix")).unwrap());
    }

    #[test]
    fn reports_a_missing_default_config() {
        let fixture = Fixture::new("missing");
        let error = create_if_missing(&fixture.config(), &fixture.runtime("other")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!fixture.config().exists());
    }

    #[test]
    fn the_sdk_link_follows_the_installed_version() {
        let fixture = Fixture::new("link");
        fixture.install("next");
        let link = fixture.config().join("node_modules/shoji_wm");
        let (old, next) = (fixture.runtime("prefix"), fixture.runtime("next"));
        update_editor_support(&fixture.config(), &old).unwrap();
        update_editor_support(&fixture.config(), &next).unwrap();
        assert_eq!(fixture.sdk_link(), next.join(SDK));

        // A link to a checkout stays; one that leads nowhere does not.
        let checkout = fixture.root.join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&checkout, &link).unwrap();
        update_editor_support(&fixture.config(), &next).unwrap();
        assert_eq!(fixture.sdk_link(), checkout);
        fs::remove_dir(&checkout).unwrap();
        update_editor_support(&fixture.config(), &next).unwrap();
        assert_eq!(fixture.sdk_link(), next.join(SDK));

        // So does a real directory.
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        update_editor_support(&fixture.config(), &next).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_dir());
    }
}
