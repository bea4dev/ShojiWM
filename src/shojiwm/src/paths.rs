//! Where the TypeScript runtime finds its entry script and the user's config.

use std::path::{Path, PathBuf};

use shojiwm_lib::runtime_api::LaunchContext;

/// `--decoration-runtime` / `SHOJI_DECORATION_RUNTIME`.
pub const DECORATION_RUNTIME_ARG: &str = "decoration-runtime";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimePathMode {
    Development,
    Installed,
}

#[derive(Debug, Clone)]
pub struct DecorationRuntimePaths {
    pub mode: RuntimePathMode,
    pub working_dir: PathBuf,
    pub script_path: PathBuf,
    pub config_path: PathBuf,
}

pub fn decoration_runtime_paths(context: &LaunchContext) -> DecorationRuntimePaths {
    let script_override = context.extra.get(DECORATION_RUNTIME_ARG).map(PathBuf::from);
    if context.dev {
        let repo_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let runtime_dir = context
            .runtime_dir
            .clone()
            .unwrap_or_else(|| repo_root.clone());
        DecorationRuntimePaths {
            mode: RuntimePathMode::Development,
            working_dir: runtime_dir.clone(),
            script_path: script_override
                .unwrap_or_else(|| runtime_dir.join("tools/decoration-runtime.ts")),
            config_path: context
                .config_path
                .clone()
                .unwrap_or_else(|| default_config_path(true)),
        }
    } else {
        let runtime_dir = installed_runtime_dir(context.runtime_dir.as_deref());
        let config_path = context
            .config_path
            .clone()
            .unwrap_or_else(|| default_config_path(false));
        DecorationRuntimePaths {
            mode: RuntimePathMode::Installed,
            working_dir: config_project_dir(&config_path),
            script_path: script_override
                .unwrap_or_else(|| runtime_dir.join("tools/decoration-runtime.ts")),
            config_path,
        }
    }
}

/// Where an installed ShojiWM has the runtime's files.
pub fn installed_runtime_dir(runtime_dir: Option<&Path>) -> PathBuf {
    runtime_dir
        .unwrap_or(Path::new("/usr/lib/shojiwm"))
        .to_path_buf()
}

/// `~/.config/shojiwm`, where the user's config belongs.
pub fn user_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("shojiwm"))
        .filter(|dir| dir.is_absolute())
}

pub fn default_config_path(dev: bool) -> PathBuf {
    if dev {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("packages/config/src/index.tsx")
    } else {
        default_installed_config_path()
    }
}

fn config_project_dir(config_path: &Path) -> PathBuf {
    let start = config_path.parent().unwrap_or_else(|| Path::new("."));
    for dir in start.ancestors() {
        if dir.join("tsconfig.json").exists() || dir.join("package.json").exists() {
            return dir.to_path_buf();
        }
    }
    start.to_path_buf()
}

fn default_installed_config_path() -> PathBuf {
    let home = home_dir();
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".config")));

    let preferred = xdg_config_home
        .as_ref()
        .map(|dir| dir.join("shojiwm/src/index.tsx"));
    let legacy = home
        .as_ref()
        .map(|home| home.join("shoji_wm/config/src/index.tsx"));

    for candidate in [preferred.as_deref(), legacy.as_deref()]
        .into_iter()
        .flatten()
    {
        if candidate.exists() {
            return candidate.to_path_buf();
        }
    }

    preferred.unwrap_or_else(|| Path::new("shojiwm/src/index.tsx").to_path_buf())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}
