//! What a Linux child installs right before exec: the Landlock grants and the seccomp filter.

use std::path::PathBuf;

/// What Landlock grants a child (applied right before exec).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandlockGrants {
    /// read/execute beneath these; `None` = everywhere
    pub read: Option<Vec<PathBuf>>,
    /// every right beneath these
    pub rw: Vec<PathBuf>,
    /// write rights only (writable but outside the read set)
    pub write_only: Vec<PathBuf>,
}

/// Socket families a Linux child may not create (seccomp, applied right before exec; the bwrap
/// process passes it on to everything it starts). Backs the `unix_socket` and — for Landlock —
/// `net_block` dimensions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketBlock {
    /// AF_UNIX (local daemons)
    pub unix: bool,
    /// AF_INET / AF_INET6
    pub inet: bool,
}

impl SocketBlock {
    pub fn any(self) -> bool {
        self.unix || self.inet
    }
}

/// Apply Landlock to the current (child) process: read where `g` grants it (everywhere unless
/// reads are restricted), write only under its writable paths. Called from `pre_exec`, right
/// before exec.
#[cfg(target_os = "linux")]
pub fn landlock_restrict(g: &LandlockGrants) -> std::io::Result<()> {
    use landlock::{
        ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, path_beneath_rules,
    };
    let abi = ABI::V5;
    let err = |e: landlock::RulesetError| std::io::Error::other(format!("landlock: {e}"));
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .map_err(err)?
        .create()
        .map_err(err)?
        .add_rules(path_beneath_rules(g.read.as_deref().unwrap_or(&[PathBuf::from("/")]), AccessFs::from_read(abi)))
        .map_err(err)?
        .add_rules(path_beneath_rules(&g.rw, AccessFs::from_all(abi)))
        .map_err(err)?
        .add_rules(path_beneath_rules(&g.write_only, AccessFs::from_write(abi)))
        .map_err(err)?
        .restrict_self()
        .map_err(err)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err(std::io::Error::other("landlock: not enforced by this kernel"));
    }
    Ok(())
}

/// Classic-BPF seccomp program refusing (EPERM) `socket(2)` for the blocked families, plus
/// `io_uring_setup` (io_uring can create sockets without the syscall), the base set every
/// confined child gets — `ptrace`, `process_vm_readv`, `process_vm_writev` (Codex
/// linux-sandbox landlock.rs:179-184) — and syscalls of a foreign architecture / the x32 ABI
/// (which would bypass the number check). Built in the parent;
/// [`child_restrict`] only installs it.
#[cfg(target_os = "linux")]
pub fn seccomp_filter(b: SocketBlock) -> std::io::Result<Vec<libc::sock_filter>> {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xC000_003E; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xC000_00B7; // AUDIT_ARCH_AARCH64
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return Err(std::io::Error::other("seccomp socket filter: unsupported architecture"));
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
        const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
        const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
        const RET_K: u16 = 0x06; // BPF_RET | BPF_K
        const ALLOW: u32 = 0x7fff_0000; // SECCOMP_RET_ALLOW
        const DENY: u32 = 0x0005_0000 | libc::EPERM as u32; // SECCOMP_RET_ERRNO | EPERM
        let mut fams: Vec<u32> = vec![];
        if b.unix {
            fams.push(libc::AF_UNIX as u32);
        }
        if b.inet {
            fams.extend([libc::AF_INET as u32, libc::AF_INET6 as u32]);
        }
        // labels: instruction indices of the two returns, known once the body length is
        let body = 10 + fams.len();
        let (allow_at, deny_at) = (body, body + 1);
        let f = |code: u16, k: u32, jt: usize, jf: usize| libc::sock_filter { code, jt: jt as u8, jf: jf as u8, k };
        let to = |target: usize, at: usize| target - (at + 1);
        let mut p = vec![
            f(LD_W_ABS, 4, 0, 0),                                            // 0: arch
            f(JEQ_K, ARCH, 0, to(deny_at, 1)),                               // 1: foreign arch → deny
            f(LD_W_ABS, 0, 0, 0),                                            // 2: syscall nr
            f(JGE_K, 0x4000_0000, to(deny_at, 3), 0),                        // 3: x32 ABI → deny
            f(JEQ_K, libc::SYS_io_uring_setup as u32, to(deny_at, 4), 0),    // 4
            f(JEQ_K, libc::SYS_ptrace as u32, to(deny_at, 5), 0),            // 5
            f(JEQ_K, libc::SYS_process_vm_readv as u32, to(deny_at, 6), 0),  // 6
            f(JEQ_K, libc::SYS_process_vm_writev as u32, to(deny_at, 7), 0), // 7
            f(JEQ_K, libc::SYS_socket as u32, 0, to(allow_at, 8)),           // 8: not socket → allow
            f(LD_W_ABS, 16, 0, 0),                                           // 9: args[0] (family)
        ];
        for (i, fam) in fams.iter().enumerate() {
            let at = 10 + i;
            p.push(f(JEQ_K, *fam, to(deny_at, at), 0));
        }
        p.push(f(RET_K, ALLOW, 0, 0));
        p.push(f(RET_K, DENY, 0, 0));
        Ok(p)
    }
}

/// In the child, right before exec: Landlock (when `rw` is given), then the seccomp socket
/// filter (when given). Only syscalls — the filter is built in the parent.
#[cfg(target_os = "linux")]
pub fn child_restrict(landlock: Option<&LandlockGrants>, filter: Option<&[libc::sock_filter]>) -> std::io::Result<()> {
    if let Some(g) = landlock {
        landlock_restrict(g)?;
    }
    if let Some(f) = filter {
        let prog = libc::sock_fprog { len: f.len() as u16, filter: f.as_ptr() as *mut libc::sock_filter };
        // SAFETY: plain prctl calls on the current (child) process; `prog` outlives them
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog as *const libc::sock_fprog) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}
