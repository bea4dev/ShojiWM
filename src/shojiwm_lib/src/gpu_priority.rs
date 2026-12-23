//! The privilege a high-priority GPU context needs, and keeping it to ourselves.
//!
//! The kernel only lets a process put its GPU work ahead of everyone else's with
//! `CAP_SYS_NICE` (i915 always asks for it, amdgpu unless the process is DRM master).
//! Without it the compositor waits in line behind the clients it draws, and a busy
//! client makes it miss frames. The installation grants the capability: as a file
//! capability on the binary (`dist/install.sh`), or as an ambient one through
//! `security.wrappers` (the NixOS module). Not having it is fine, only slower.
//!
//! [`crate::cpu_priority`] uses the same capability. It stays permitted, for GPUs plugged
//! in later and restarted config runtimes, but is only effective while it is needed, and
//! programs ShojiWM starts never inherit it.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

const CAP_SYS_NICE: u32 = 23;
const SYS_NICE_BIT: u32 = 1 << CAP_SYS_NICE;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// Set by `dist/shojiwm-session`, see [`restore_saved_environment`].
const SAVED_ENV_PREFIX: &str = "SHOJI_RESTORE_ENV_";

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// The calling thread's capabilities; `CAP_SYS_NICE` is in the first element.
fn capabilities() -> io::Result<[CapData; 2]> {
    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    // SAFETY: version 3 reads one header and writes two data elements.
    let result = unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) };
    if result == 0 {
        Ok(data)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn set_capabilities(data: &[CapData; 2]) -> io::Result<()> {
    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    // SAFETY: version 3 reads one header and two data elements.
    let result = unsafe { libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `caps` as ShojiWM keeps them between context creations.
fn at_rest(mut caps: [CapData; 2]) -> [CapData; 2] {
    caps[0].effective &= !SYS_NICE_BIT;
    caps[0].inheritable &= !SYS_NICE_BIT;
    caps
}

/// Take the capability out of everything that outlives an `exec`. Capabilities belong
/// to threads, so this has to run before the first one is started.
pub(crate) fn init() {
    let Ok(caps) = capabilities() else {
        return;
    };
    if caps[0].permitted & SYS_NICE_BIT == 0 {
        return;
    }
    // Dropping it from the inheritable set also drops it from the ambient one, which is
    // what a child process would otherwise get.
    if let Err(error) = set_capabilities(&at_rest(caps)) {
        eprintln!("shoji_wm: failed to lower CAP_SYS_NICE: {error}");
    }
    // Gaining a capability from the file marks the process undumpable, which would make
    // its core dumps readable by root only.
    // SAFETY: PR_SET_DUMPABLE takes one integer.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
}

/// Whether [`with_privilege`] can raise the capability.
pub(crate) fn is_permitted() -> bool {
    capabilities().is_ok_and(|caps| caps[0].permitted & SYS_NICE_BIT != 0)
}

/// Run `f` with `CAP_SYS_NICE` effective, if this process was given it.
pub(crate) fn with_privilege<T>(f: impl FnOnce() -> T) -> T {
    /// Lowers it again on the way out, a panic in `f` included.
    struct Lower([CapData; 2]);
    impl Drop for Lower {
        fn drop(&mut self) {
            if let Err(error) = set_capabilities(&self.0) {
                tracing::warn!(?error, "failed to lower CAP_SYS_NICE");
            }
        }
    }

    let _lower = capabilities()
        .ok()
        .filter(|caps| caps[0].permitted & SYS_NICE_BIT != 0)
        .and_then(|caps| {
            let mut raised = caps;
            raised[0].effective |= SYS_NICE_BIT;
            match set_capabilities(&raised) {
                Ok(()) => Some(Lower(at_rest(caps))),
                Err(error) => {
                    tracing::warn!(?error, "failed to raise CAP_SYS_NICE");
                    None
                }
            }
        });
    f()
}

/// Put back the variables a privileged start removes from the environment.
///
/// The dynamic loader (file capabilities) and NixOS's wrapper (ambient ones) drop
/// `LD_LIBRARY_PATH`, `TZDIR`, `TMPDIR` and the like, so that they cannot steer the
/// privileged program. The programs started from the session still need them, so
/// `dist/shojiwm-session` saves them under another name. The loader has read its own
/// variables by now: what is restored here only reaches child processes.
pub(crate) fn restore_saved_environment() {
    let saved: Vec<_> = std::env::vars_os()
        .filter_map(|(key, value)| {
            let name = key.as_bytes().strip_prefix(SAVED_ENV_PREFIX.as_bytes())?;
            let name = OsString::from_vec(name.to_vec());
            Some((key, name, value))
        })
        .collect();
    for (key, name, saved) in saved {
        crate::process_env::remove_var(&key);
        if name.is_empty() {
            continue;
        }
        let current = std::env::var_os(&name);
        if let Some(value) = restored_value(&name, current, saved) {
            crate::process_env::set_var(&name, value);
        }
    }
}

/// What `name` becomes, `None` to leave it. Anything set since (the Nix package puts its
/// own libraries in `LD_LIBRARY_PATH`) goes first, as if nothing had been removed.
fn restored_value(name: &OsString, current: Option<OsString>, saved: OsString) -> Option<OsString> {
    let Some(mut current) = current.filter(|current| !current.is_empty()) else {
        return Some(saved);
    };
    if name != "LD_LIBRARY_PATH" || current == saved {
        return None;
    }
    current.push(":");
    current.push(saved);
    Some(current)
}

/// Context flags for the seat's keymap. In a process that gained a file capability
/// libxkbcommon ignores `XKB_DEFAULT_LAYOUT` and the rest of its variables unless told
/// otherwise, and a keyboard layout chosen that way would silently be lost.
pub(crate) fn xkb_context_flags() -> xkbcommon::xkb::ContextFlags {
    /// `XKB_CONTEXT_NO_SECURE_GETENV`, which the bindings do not have.
    const NO_SECURE_GETENV: xkbcommon::xkb::ContextFlags = 1 << 2;
    // SAFETY: getauxval only reads the process's auxiliary vector.
    if unsafe { libc::getauxval(libc::AT_SECURE) } != 0 {
        NO_SECURE_GETENV
    } else {
        xkbcommon::xkb::CONTEXT_NO_FLAGS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_rest_keeps_the_capability_permitted_only() {
        let other = 1 << 5;
        let all = CapData {
            effective: SYS_NICE_BIT | other,
            permitted: SYS_NICE_BIT | other,
            inheritable: SYS_NICE_BIT | other,
        };
        let rest = at_rest([all, all]);
        assert_eq!(rest[0].effective, other);
        assert_eq!(rest[0].permitted, SYS_NICE_BIT | other);
        assert_eq!(rest[0].inheritable, other);
        assert_eq!(rest[1], all);
    }

    #[test]
    fn with_privilege_raises_only_what_is_permitted() {
        let before = capabilities().unwrap();
        // Raised inside, where the test runs with the capability at all.
        let inside = with_privilege(|| capabilities().unwrap()[0].effective);
        assert_eq!(inside & SYS_NICE_BIT, before[0].permitted & SYS_NICE_BIT);
        assert_eq!(capabilities().unwrap()[0].permitted, before[0].permitted);
        assert_eq!(capabilities().unwrap()[0].effective & SYS_NICE_BIT, 0);
    }

    #[test]
    fn saved_variables_come_back() {
        let os = OsString::from;
        let path = os("LD_LIBRARY_PATH");
        assert_eq!(restored_value(&path, None, os("/jack")), Some(os("/jack")));
        assert_eq!(
            restored_value(&path, Some(os("/nix/a")), os("/jack")),
            Some(os("/nix/a:/jack"))
        );
        // Started without the privilege, so nothing had been removed.
        assert_eq!(restored_value(&path, Some(os("/jack")), os("/jack")), None);
        let tz = os("TZDIR");
        assert_eq!(restored_value(&tz, None, os("/z")), Some(os("/z")));
        assert_eq!(restored_value(&tz, Some(os("/y")), os("/z")), None);
    }
}
