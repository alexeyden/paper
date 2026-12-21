//! Automatic previews run only on supported Linux ABIs, after reading stdin
//! and loading font data. Never retry a failed sandbox setup unrestricted.
use anyhow::Result;

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub fn enter() -> Result<()> {
    anyhow::bail!("sandbox unavailable on this platform")
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub fn enter() -> Result<()> {
    use libc::*;
    use std::io;

    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;

    let ins = |code: u32, jt, jf, k| sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |offset| ins(BPF_LD | BPF_W | BPF_ABS, 0, 0, offset);
    let eq = |value, yes, no| ins(BPF_JMP | BPF_JEQ | BPF_K, yes, no, value);
    let ret = |action| ins(BPF_RET | BPF_K, 0, 0, action);
    // seccomp_data starts with syscall number, architecture, IP, args[6].
    let mut filter = vec![
        load(4),
        eq(ARCH, 1, 0),
        ret(SECCOMP_RET_KILL_PROCESS),
        load(0),
        eq(SYS_write as u32, 0, 5),
        load(16),
        eq(1, 1, 0),
        eq(2, 0, 1),
        ret(SECCOMP_RET_ALLOW),
        ret(SECCOMP_RET_ERRNO | EPERM as u32),
    ];
    for syscall in [
        SYS_brk,
        SYS_mmap,
        SYS_munmap,
        SYS_mremap,
        SYS_madvise,
        SYS_mprotect,
        SYS_clock_gettime,
        SYS_getrandom,
        SYS_futex,
        SYS_rt_sigreturn,
        SYS_rt_sigprocmask,
        SYS_sigaltstack,
        SYS_exit,
        SYS_exit_group,
    ] {
        filter.push(eq(syscall as u32, 0, 1));
        filter.push(ret(SECCOMP_RET_ALLOW));
    }
    filter.push(ret(SECCOMP_RET_ERRNO | EPERM as u32));
    let program = sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the kernel copies the program synchronously from the live vector.
    unsafe {
        for (resource, bytes) in [
            (RLIMIT_CORE, 0),
            (RLIMIT_AS, 768 << 20),
            (RLIMIT_FSIZE, 80 << 20),
        ] {
            let limit = rlimit {
                rlim_cur: bytes,
                rlim_max: bytes,
            };
            if setrlimit(resource, &limit) != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program) != 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}
