//! Conservative procfs visibility and writable mount alias checks for bubblewrap.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct Mount {
    device: Vec<u8>,
    root: PathBuf,
    target: PathBuf,
    filesystem: Vec<u8>,
    options: Vec<Vec<u8>>,
}

fn invalid() -> io::Error {
    io::Error::other("cannot prove mount or procfs visibility")
}

fn path_field(raw: &[u8]) -> io::Result<PathBuf> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] != b'\\' {
            out.push(raw[i]);
            i += 1;
            continue;
        }
        if i + 3 >= raw.len() || !raw[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b)) {
            return Err(invalid());
        }
        let n = ((raw[i + 1] - b'0') as u16) * 64 + ((raw[i + 2] - b'0') as u16) * 8 + (raw[i + 3] - b'0') as u16;
        if n > 255 {
            return Err(invalid());
        }
        out.push(n as u8);
        i += 4;
    }
    Ok(PathBuf::from(OsString::from_vec(out)))
}

fn mounts() -> io::Result<Vec<Mount>> {
    let data = std::fs::read("/proc/self/mountinfo")?;
    let mut out = Vec::new();
    for line in data.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.split(|b| *b == b' ').collect();
        let sep = fields.iter().position(|x| *x == b"-").ok_or_else(invalid)?;
        if sep < 6 || fields.len() <= sep + 3 {
            return Err(invalid());
        }
        let mut options: Vec<Vec<u8>> = fields[5].split(|b| *b == b',').map(|x| x.to_vec()).collect();
        options.extend(fields[sep + 3].split(|b| *b == b',').map(|x| x.to_vec()));
        out.push(Mount {
            device: fields[2].to_vec(),
            root: path_field(fields[3])?,
            target: path_field(fields[4])?,
            filesystem: fields[sep + 1].to_vec(),
            options,
        });
    }
    if out.is_empty() {
        return Err(invalid());
    }
    Ok(out)
}

/// Require the procfs PID view to match our namespace and reject filtered or ambiguous mounts.
fn validate_proc(table: &[Mount]) -> io::Result<()> {
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c"/proc".as_ptr(), &mut stat) } != 0 || stat.f_type as u64 != 0x9fa0 {
        return Err(invalid());
    }
    // Name is an opaque byte string too; decode only the numeric namespace field.
    let status = std::fs::read("/proc/self/status")?;
    let ids: Vec<u32> = status
        .split(|b| *b == b'\n')
        .find_map(|line| line.strip_prefix(b"NSpid:"))
        .ok_or_else(invalid)?
        .split(|b| b.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .map(|field| std::str::from_utf8(field).map_err(|_| invalid())?.parse().map_err(|_| invalid()))
        .collect::<io::Result<_>>()?;
    if ids.as_slice() != [std::process::id()] {
        return Err(invalid());
    }
    let proc_mounts: Vec<_> = table.iter().filter(|m| m.target == Path::new("/proc")).collect();
    if proc_mounts.is_empty() {
        return Err(invalid());
    }
    for m in proc_mounts {
        if m.filesystem != b"proc"
            || m.root != Path::new("/")
            || m.options.iter().any(|o| {
                (o.starts_with(b"hidepid=") && o != b"hidepid=0" && o != b"hidepid=off") || o.starts_with(b"subset=")
            })
        {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn visible_proc() -> io::Result<()> {
    validate_proc(&mounts()?)
}

/// All mount views containing `path`, including hidden overmounts: false positives are safe.
fn addresses<'a>(table: &'a [Mount], path: &Path) -> io::Result<Vec<(&'a [u8], PathBuf)>> {
    let out: Vec<_> = table
        .iter()
        .filter_map(|m| path.strip_prefix(&m.target).ok().map(|suffix| (m.device.as_slice(), m.root.join(suffix))))
        .collect();
    if out.is_empty() {
        return Err(invalid());
    }
    Ok(out)
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Reject writable access to the protection registry, including through nested bind mounts.
pub(super) fn writable_mounts_safe(roots: &[PathBuf], registry: Option<&Path>) -> io::Result<bool> {
    if registry.is_none() {
        return Ok(true);
    }
    let table = mounts()?;
    validate_proc(&table)?;
    writable_mounts_safe_in(&table, roots, registry)
}

fn writable_mounts_safe_in(table: &[Mount], roots: &[PathBuf], registry: Option<&Path>) -> io::Result<bool> {
    let registry_addresses = if let Some(registry) = registry { addresses(table, registry)? } else { vec![] };
    for root in roots {
        let mut root_addresses = addresses(table, root)?;
        // A bind mount below a writable root is writable too, even if the root's own
        // backing address is unrelated to the registry.
        root_addresses
            .extend(table.iter().filter(|m| m.target.starts_with(root)).map(|m| (m.device.as_slice(), m.root.clone())));
        if root_addresses.iter().any(|(d, p)| registry_addresses.iter().any(|(r, q)| d == r && overlap(p, q))) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn capable(args: &[&str]) -> bool {
        Command::new("unshare")
            .args(args)
            .arg("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn filesystem_type_does_not_create_a_gap() {
        for fs in [b"overlay".as_slice(), b"fuse.test", b"nfs", b"9p"] {
            let table = vec![Mount {
                device: b"0:1".to_vec(),
                root: PathBuf::from("/"),
                target: PathBuf::from("/"),
                filesystem: fs.to_vec(),
                options: vec![],
            }];
            assert!(
                writable_mounts_safe_in(&table, &[PathBuf::from("/workspace")], Some(Path::new("/tmp/registry")))
                    .unwrap()
            );
            assert!(
                !writable_mounts_safe_in(&table, &[PathBuf::from("/tmp")], Some(Path::new("/tmp/registry"))).unwrap()
            );
        }
    }

    #[test]
    fn non_utf8_own_process_name_does_not_hide_pid_view() {
        if std::env::var_os("MARE_S7_NONUTF8_SELF").is_some() {
            if visible_proc().is_err() {
                eprintln!("skipped: complete procfs visibility is unavailable");
                return;
            }
            std::fs::write("/proc/self/comm", b"\xffself").unwrap();
            assert!(std::str::from_utf8(&std::fs::read("/proc/self/status").unwrap()).is_err());
            assert!(visible_proc().is_ok(), "only the ASCII NSpid field must be decoded");
            assert!(super::super::bwrap_guard::group_has_live_processes(u32::MAX).is_ok());
            return;
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ossandbox::mount_inspection::tests::non_utf8_own_process_name_does_not_hide_pid_view",
                "--nocapture",
            ])
            .env("MARE_S7_NONUTF8_SELF", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn rejects_procfs_from_an_ancestor_pid_namespace() {
        if std::env::var_os("MARE_S7_PIDNS_CHILD").is_some() {
            let mut command = Command::new("sleep");
            command.arg("30").process_group(0);
            let mut child = command.spawn().unwrap();
            assert!(visible_proc().is_err(), "ancestor procfs must not be treated as complete");
            assert!(super::super::bwrap_guard::group_has_live_processes(child.id()).is_err());
            child.kill().unwrap();
            child.wait().unwrap();
            return;
        }
        if !capable(&["--user", "--map-root-user", "--pid", "--fork"]) {
            return;
        }
        let status = Command::new("unshare")
            .args(["--user", "--map-root-user", "--pid", "--fork"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ossandbox::mount_inspection::tests::rejects_procfs_from_an_ancestor_pid_namespace",
                "--nocapture",
            ])
            .env("MARE_S7_PIDNS_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn rejects_filtered_procfs() {
        if std::env::var_os("MARE_S7_HIDEPID_CHILD").is_some() {
            assert!(visible_proc().is_ok(), "procfs mounted for the current namespace is valid");
            assert!(Command::new("mount").args(["-o", "remount,hidepid=2", "/proc"]).status().unwrap().success());
            assert!(visible_proc().is_err(), "hidden proc entries make group emptiness unknown");
            return;
        }
        if !capable(&["--user", "--map-root-user", "--pid", "--mount", "--fork", "--mount-proc"]) {
            return;
        }
        let status = Command::new("unshare")
            .args(["--user", "--map-root-user", "--pid", "--mount", "--fork", "--mount-proc"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "ossandbox::mount_inspection::tests::rejects_filtered_procfs", "--nocapture"])
            .env("MARE_S7_HIDEPID_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn rejects_real_bind_mount_aliases() {
        if let Some(root) = std::env::var_os("MARE_S7_BIND_CHILD") {
            let base = PathBuf::from(root);
            let registry = base.join("registry");
            let normal = base.join("normal");
            let root_alias = base.join("root alias");
            let ancestor_alias = base.join("ancestor-alias");
            let descendant_alias = base.join("descendant-alias");
            let nested = base.join("nested");
            let self_alias = base.join("self-alias");
            let extra_alias = base.join("extra-alias");
            for path in [
                &registry,
                &normal,
                &root_alias,
                &ancestor_alias,
                &descendant_alias,
                &nested,
                &self_alias,
                &extra_alias,
            ] {
                std::fs::create_dir(path).unwrap();
            }
            std::fs::create_dir(registry.join("subdir")).unwrap();
            std::fs::create_dir(nested.join("alias")).unwrap();
            std::fs::create_dir(self_alias.join("alias")).unwrap();
            let bind = |src: &Path, dst: &Path| {
                assert!(Command::new("mount").arg("--bind").arg(src).arg(dst).status().unwrap().success())
            };
            assert!(writable_mounts_safe(std::slice::from_ref(&normal), Some(&registry)).unwrap());
            bind(&registry, &root_alias);
            assert!(!writable_mounts_safe(std::slice::from_ref(&root_alias), Some(&registry)).unwrap());
            super::super::bwrap_guard::TEST_REGISTRY.with(|slot| *slot.borrow_mut() = Some(registry.clone()));
            let registry_alias_policy = super::super::Policy::build(
                super::super::Level::WorkspaceWrite,
                &root_alias,
                None,
                &mlua::Value::Boolean(true),
            )
            .unwrap();
            assert!(!super::super::bwrap_guard::registry_safe(&registry_alias_policy));
            assert!(registry_alias_policy.bwrap_metadata_gap(), "registry alias must be a policy gap");
            super::super::bwrap_guard::TEST_REGISTRY.with(|slot| *slot.borrow_mut() = None);
            bind(&base, &ancestor_alias);
            assert!(!writable_mounts_safe(std::slice::from_ref(&ancestor_alias), Some(&registry)).unwrap());
            bind(&registry.join("subdir"), &descendant_alias);
            assert!(!writable_mounts_safe(std::slice::from_ref(&descendant_alias), Some(&registry)).unwrap());
            bind(&registry, &nested.join("alias"));
            assert!(!writable_mounts_safe(std::slice::from_ref(&nested), Some(&registry)).unwrap());
            bind(&self_alias, &self_alias.join("alias"));
            assert!(writable_mounts_safe(std::slice::from_ref(&self_alias), Some(&registry)).unwrap());
            let policy = super::super::Policy::build(
                super::super::Level::WorkspaceWrite,
                &self_alias,
                None,
                &mlua::Value::Boolean(true),
            )
            .unwrap();
            assert!(!policy.bwrap_metadata_gap(), "a workspace alias must not itself create a gap");
            if super::super::backend() == super::super::Backend::Bwrap {
                let prepared = super::super::Prepared::from_policy(policy, &self_alias).unwrap();
                let lua = mlua::Lua::new();
                assert_eq!(prepared.report(&lua).unwrap().get::<String>("enforcement").unwrap(), "full");
            }
            bind(&normal, &extra_alias);
            assert!(writable_mounts_safe(&[normal, extra_alias], Some(&registry)).unwrap());
            return;
        }
        if !capable(&["--user", "--map-root-user", "--mount"]) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let status = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "ossandbox::mount_inspection::tests::rejects_real_bind_mount_aliases", "--nocapture"])
            .env("MARE_S7_BIND_CHILD", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
    }
}
