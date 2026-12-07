//! bwrap invocation + always-on hardening for the analysis sandbox.
//!
//! Ported from txresbench `code_sandbox/sandbox.rs` (the security core is KEPT
//! verbatim where it matters), collapsed to Linux-only + single-rootfs +
//! companion-driven (no lit/progress/workflow/MCP/attachment coupling — DEC-3).
//! The argv BUILDER is OS-independent (so it compiles + unit-tests everywhere);
//! only the execution path is `#[cfg(target_os = "linux")]`.

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::process::Stdio;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use tokio::process::Command;

use txresbench_core::AppError;

use super::settings::SandboxResourceLimits;
use super::types::{HardeningCapabilities, MountMode, PidNsMode, SandboxContext, ExtraMount};
#[cfg(target_os = "linux")]
use super::types::{require_filter, CgroupMode, RELEASE_BUILD, SeccompMode};

/// Per-call output cap (1 MiB).
pub const OUTPUT_CAP_BYTES: usize = 1024 * 1024;

/// Shell / runtime config files an analysis command must NOT read or write —
/// masked with an empty regular file so reads return empty + writes fail EROFS.
const DANGEROUS_DOTFILES: &[&str] = &[
    ".gitconfig",
    ".gitmodules",
    ".bashrc",
    ".bash_profile",
    ".zshrc",
    ".zprofile",
    ".profile",
    ".Rprofile",
    ".Renviron",
];

pub(crate) const SYNTHETIC_PASSWD: &str =
    "analyst:x:1001:1001:Analyst:/home/analyst:/bin/bash\n";
pub(crate) const SYNTHETIC_GROUP: &str = "analyst:x:1001:\n";

/// The in-sandbox home (workspace bind + chdir).
const SANDBOX_HOME: &str = "/home/analyst";

// ─────────────────────────── argv builder (OS-independent) ───────────────────

/// The fixed in-sandbox path a host progress FIFO binds at, exported to the
/// analysis script as `$TXR_PROGRESS_FIFO` (ITEM-5). Under `/tmp` (a tmpfs the
/// bind is applied over, in argv order).
pub const PROGRESS_FIFO_SANDBOX_PATH: &str = "/tmp/.txr_progress";

/// The sandbox's `PATH`: the conda env first (the scientific Python stack), then the system dirs. A stacked
/// method run puts the method's own `/opt/txr-layer/bin` ahead of it (`stack::build_stacked_bwrap_argv`).
pub(crate) const SANDBOX_PATH: &str =
    "/opt/venv/bin:/opt/conda/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Every path inside the rootfs image that [`build_bwrap_argv`] binds (`<rootfs>/<path>`), in argv
/// order. A stacked run refuses a base image with a symbolic link in any of them
/// (`stack::image_bind_sources`); `rootfs_bind_paths_match_the_argv` pins this list to the argv.
pub(crate) const ROOTFS_BIND_PATHS: [&str; 6] =
    ["usr", "etc/ssl/certs", "etc/resolv.conf", "etc/alternatives", "etc/R", "opt"];

/// Every environment variable that must carry the per-run CPU budget, in argv
/// order. The sandbox prefix sets each to `1` (the default budget), and the
/// stacked override (`stack::build_stacked_bwrap_argv`) raises each to the
/// per-method `n_cpu` cap AFTER the prefix (last-wins) — ONE list, used in
/// BOTH places, so the two cannot drift. These libraries size their thread
/// pools by the VISIBLE cores while the sandbox runs under
/// `prlimit --nproc=512`: on a many-core host that auto-detect loses against
/// RLIMIT_NPROC and the run aborts (the 3 TensorFlow methods fail at fit,
/// `pthread_create() failed`). The first three are the original
/// BLAS/LAPACK + OpenMP trio (kept in their pin order); the rest cap
/// TensorFlow's intra/inter-op pools, numexpr, numba, loky (joblib), polars,
/// rayon and R's pools (data.table, mclapply) plus the OpenMP hard limit.
/// numba, numexpr and OpenMP treat the value as a hard maximum, so a method
/// that asks for more threads than its budget is clipped or refused by the
/// library; that is intended (the contract says "at most `threads` threads").
pub(crate) const THREAD_CAP_VARS: &[&str] = &[
    "OMP_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "TF_NUM_INTRAOP_THREADS",
    "TF_NUM_INTEROP_THREADS",
    "NUMEXPR_NUM_THREADS",
    "NUMEXPR_MAX_THREADS",
    "NUMBA_NUM_THREADS",
    "LOKY_MAX_CPU_COUNT",
    "POLARS_MAX_THREADS",
    "RAYON_NUM_THREADS",
    "MC_CORES",
    "R_DATATABLE_NUM_THREADS",
    "OMP_THREAD_LIMIT",
];

/// Build the full bwrap argv: hardening prefix + prlimit tail + `/bin/bash -lc
/// <cmd>`. `rootfs_dir` is the squashfuse mount dir (contains `usr/`).
/// `progress_fifo_src` (when `Some`) binds a host FIFO at
/// [`PROGRESS_FIFO_SANDBOX_PATH`] + exports `$TXR_PROGRESS_FIFO`; `None` yields
/// a byte-identical argv to the no-FIFO case.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_bwrap_argv(
    caps: &HardeningCapabilities,
    ctx: &SandboxContext,
    rootfs_dir: &Path,
    user_cmd: &str,
    passwd_path: &Path,
    group_path: &Path,
    mask_path: &Path,
    seccomp_fd: Option<i32>,
    limits: &SandboxResourceLimits,
    extra_mounts: &[ExtraMount],
    progress_fifo_src: Option<&str>,
) -> Vec<String> {
    let rootfs = rootfs_dir.to_str().unwrap_or_default();
    let workspace = ctx.workspace.to_string_lossy().to_string();

    // SECURITY: --clearenv wipes the server's entire environment (DATABASE_URL,
    // JWT secret, every *_API_KEY) before any --setenv. Network egress is BLOCKED
    // (`--unshare-net`, FB MEDIUM-1 / user decision): single-cell analysis needs
    // no runtime network — the rootfs is pre-provisioned at build time — so the
    // sandbox has no loopback (no reach to the embedded Postgres / app API, no
    // SSRF) and no outbound path even if --clearenv were ever bypassed.
    let mut argv: Vec<String> = vec![
        "--clearenv".into(),
        "--unshare-user".into(),
        "--uid".into(),
        "1001".into(),
        "--gid".into(),
        "1001".into(),
        "--unshare-uts".into(),
        "--unshare-ipc".into(),
        "--unshare-cgroup-try".into(),
        "--unshare-net".into(),
        "--new-session".into(),
        "--die-with-parent".into(),
        // ROOTFS is bound READ-ONLY.
        "--ro-bind".into(),
        format!("{rootfs}/usr"),
        "/usr".into(),
        // CA certs only (LOW-1): never expose /etc/ssl/private (host TLS keys).
        "--ro-bind-try".into(),
        "/etc/ssl/certs".into(),
        "/etc/ssl/certs".into(),
        "--ro-bind-try".into(),
        format!("{rootfs}/etc/ssl/certs"),
        "/etc/ssl/certs".into(),
        // resolv.conf is harmless with --unshare-net (no resolver reachable); kept
        // ro-bind-try so any tool that stats it doesn't error.
        "--ro-bind-try".into(),
        "/etc/resolv.conf".into(),
        "/etc/resolv.conf".into(),
        "--ro-bind-try".into(),
        format!("{rootfs}/etc/resolv.conf"),
        "/etc/resolv.conf".into(),
        // Debian alternatives (BLAS/LAPACK symlink chain) + R config.
        "--ro-bind-try".into(),
        format!("{rootfs}/etc/alternatives"),
        "/etc/alternatives".into(),
        "--ro-bind-try".into(),
        format!("{rootfs}/etc/R"),
        "/etc/R".into(),
        // The scientific Python stack lives under `/opt`: a uv venv at `/opt/venv`
        // (the schema-5 OCI env-image) or a conda env at `/opt/conda` (legacy
        // schema-2 embedded rootfs, ITEM-11). Bind it read-only so `python3`
        // (via the PATH prefix below, which lists BOTH bins) resolves to the
        // science interpreter, not the base `/usr/local/bin/python3`. `-try`: a
        // rootfs without /opt (schema 1 / minimal) still binds cleanly.
        "--ro-bind-try".into(),
        format!("{rootfs}/opt"),
        "/opt".into(),
        "--ro-bind".into(),
        passwd_path.display().to_string(),
        "/etc/passwd".into(),
        "--ro-bind".into(),
        group_path.display().to_string(),
        "/etc/group".into(),
        "--symlink".into(),
        "usr/bin".into(),
        "/bin".into(),
        "--symlink".into(),
        "usr/sbin".into(),
        "/sbin".into(),
        "--symlink".into(),
        "usr/lib".into(),
        "/lib".into(),
        "--symlink".into(),
        "usr/lib64".into(),
        "/lib64".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--bind".into(),
        workspace,
        SANDBOX_HOME.into(),
        "--chdir".into(),
        SANDBOX_HOME.into(),
        "--setenv".into(),
        "HOME".into(),
        SANDBOX_HOME.into(),
        "--setenv".into(),
        "USER".into(),
        "analyst".into(),
        "--setenv".into(),
        "PATH".into(),
        SANDBOX_PATH.into(),
        "--setenv".into(),
        "LANG".into(),
        "C.UTF-8".into(),
        "--setenv".into(),
        "LC_ALL".into(),
        "C.UTF-8".into(),
        "--setenv".into(),
        "TERM".into(),
        "dumb".into(),
    ];

    // Thread budget: every variable of THREAD_CAP_VARS is capped at ONE
    // thread by default. These pools size themselves by the VISIBLE
    // cores while the sandbox runs under prlimit --nproc=512 — on a
    // many-core host that auto-detect regularly loses against
    // RLIMIT_NPROC (TensorFlow aborts at fit: "pthread_create() failed").
    // The default budget is `1`, so the n_cpu = 1 case and any non-stacked
    // run are capped too; a stacked run raises each variable to its
    // per-method n_cpu cap AFTER here (stack.rs, last-wins).
    for var in THREAD_CAP_VARS {
        argv.push("--setenv".into());
        argv.push((*var).into());
        argv.push("1".into());
    }

    // Dotfile masks.
    let mask_src = mask_path.display().to_string();
    for dotfile in DANGEROUS_DOTFILES {
        argv.push("--ro-bind".into());
        argv.push(mask_src.clone());
        argv.push(format!("{SANDBOX_HOME}/{dotfile}"));
    }

    // PID namespace + /proc handling. Only Strict is ever reached — the probe
    // (probes::pidns_accept) REFUSES any non-strict mode and self-disables the
    // sandbox (FB HIGH-1), so no argv path binds the HOST /proc. The non-strict
    // arms are defensive no-ops: they intentionally do NOT `--dev-bind /proc`
    // (that would expose /proc/<server_pid>/environ = secret exfil).
    match caps.pid_namespace {
        PidNsMode::Strict => {
            argv.push("--unshare-pid".into());
            argv.push("--as-pid-1".into());
            argv.push("--proc".into());
            argv.push("/proc".into());
        }
        // Never reached (probe refuses these); no host /proc bind, ever.
        PidNsMode::DevBindFallback | PidNsMode::Disabled => {}
    }

    // /proc-file masks (defense-in-depth in Strict; critical in DevBindFallback).
    for masked in ["/proc/sysrq-trigger", "/proc/kcore", "/proc/kallsyms", "/proc/kmsg"] {
        argv.push("--ro-bind".into());
        argv.push("/dev/null".into());
        argv.push(masked.into());
    }

    // Extra input/output mounts (count matrices, BAMs, result dirs). ReadOnly →
    // --ro-bind-try, ReadWrite → --bind. Placed after the hardening prefix, and
    // BEFORE the `--` terminator, so they can never shadow the hardening flags.
    for m in extra_mounts {
        let host = m.host_path.display().to_string();
        match m.mode {
            MountMode::ReadOnly => {
                argv.push("--ro-bind-try".into());
                argv.push(host);
                argv.push(m.sandbox_path.clone());
            }
            MountMode::ReadWrite => {
                argv.push("--bind".into());
                argv.push(host);
                argv.push(m.sandbox_path.clone());
            }
        }
    }

    // Optional progress FIFO: bind the host FIFO over a tmpfs path (applied in
    // argv order, AFTER `--tmpfs /tmp`) + export its path. The analysis script
    // writes structured `phase|pct|message` lines the streaming runner drains
    // (ITEM-5). `None` → this block is skipped (byte-identical argv).
    if let Some(fifo) = progress_fifo_src {
        argv.push("--bind".into());
        argv.push(fifo.to_string());
        argv.push(PROGRESS_FIFO_SANDBOX_PATH.into());
        argv.push("--setenv".into());
        argv.push("TXR_PROGRESS_FIFO".into());
        argv.push(PROGRESS_FIFO_SANDBOX_PATH.into());
    }

    // Optional seccomp filter on a well-known fd we dup2 to.
    if let Some(fd) = seccomp_fd {
        argv.push("--seccomp".into());
        argv.push(fd.to_string());
    }

    // CVE-2024-32462: terminator BEFORE the sub-command. Everything after is data.
    argv.push("--".into());

    // prlimit applies rlimits to the workload (not bwrap's helper forks).
    argv.push("/usr/bin/prlimit".into());
    argv.push(format!("--nproc={}", limits.nproc_max));
    argv.push(format!("--as={}", limits.address_space_bytes));
    argv.push(format!("--fsize={}", limits.fsize_bytes));
    argv.push(format!("--nofile={}", limits.nofile_max));
    argv.push("--core=0".into());
    argv.push(format!("--cpu={}", limits.cpu_secs_max));
    argv.push("--".into());
    argv.push("/bin/bash".into());
    argv.push("-lc".into());
    argv.push(user_cmd.to_string());

    argv
}

// ─────────────────── synthetic identity (OS-independent) ──────────────────

pub(crate) struct SyntheticIdentity {
    passwd: PathBuf,
    group: PathBuf,
    /// Empty REGULAR file (NOT /dev/null — a char device on a `nodev` ro-bind
    /// returns EACCES when bash sources a profile) used as the dotfile-mask bind.
    mask: PathBuf,
}

impl SyntheticIdentity {
    /// Ensure the synthetic passwd/group/empty files exist under
    /// `<workspace_root>/identity/` (OUTSIDE the per-job workspace bind, so the
    /// sandboxed shell cannot tamper with them). Idempotent.
    pub(crate) fn ensure(workspace_root: &Path) -> Result<Self, AppError> {
        let dir = workspace_root.join("identity");
        std::fs::create_dir_all(&dir).map_err(|e| identity_err("mkdir identity", e))?;
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        let mask = dir.join("empty");
        write_if_changed(&passwd, SYNTHETIC_PASSWD).map_err(|e| identity_err("write passwd", e))?;
        write_if_changed(&group, SYNTHETIC_GROUP).map_err(|e| identity_err("write group", e))?;
        write_if_changed(&mask, "").map_err(|e| identity_err("write empty mask", e))?;
        Ok(Self { passwd, group, mask })
    }

    pub(crate) fn passwd(&self) -> &Path {
        &self.passwd
    }
    pub(crate) fn group(&self) -> &Path {
        &self.group
    }
    pub(crate) fn mask(&self) -> &Path {
        &self.mask
    }
}

fn identity_err(what: &str, e: std::io::Error) -> AppError {
    AppError::new(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "WORKSPACE_INIT_FAILED",
        format!("{what}: {e}"),
    )
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    match std::fs::read_to_string(path) {
        Ok(existing) if existing == content => Ok(()),
        _ => std::fs::write(path, content),
    }
}

// ─────────────────────────── Linux execution path ───────────────────────────

/// Per-call seccomp pipe (bytes precompiled at boot).
#[cfg(target_os = "linux")]
pub(crate) struct SeccompPipe {
    read_fd: RawFd,
    target_fd: i32,
}

#[cfg(target_os = "linux")]
impl SeccompPipe {
    fn install(bpf: Arc<Vec<u8>>) -> Result<Self, AppError> {
        let mut fds: [libc::c_int; 2] = [0; 2];
        let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if ret < 0 {
            return Err(AppError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "SECCOMP_PIPE_FAILED",
                format!("pipe2: {}", std::io::Error::last_os_error()),
            ));
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        let total = bpf.len();
        tokio::spawn(async move {
            let bytes: &[u8] = bpf.as_ref();
            let mut off = 0usize;
            while off < bytes.len() {
                let n = unsafe {
                    libc::write(
                        write_fd,
                        bytes[off..].as_ptr() as *const libc::c_void,
                        bytes.len() - off,
                    )
                };
                if n > 0 {
                    off += n as usize;
                    continue;
                }
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if n < 0 && (errno == libc::EINTR || errno == libc::EAGAIN) {
                    continue;
                }
                break;
            }
            unsafe { libc::close(write_fd) };
            if off < total {
                tracing::error!(written = off, expected = total, "sandbox: seccomp BPF write truncated — the call WILL fail");
            }
        });
        Ok(Self { read_fd, target_fd: 7 })
    }

    fn read_fd(&self) -> RawFd {
        self.read_fd
    }
    /// The fd number the child receives via `dup2` (the compiled-BPF pipe end) —
    /// the number the argv's `--seccomp <fd>` must name. `pub(crate)` so the
    /// stacked run seam builds its argv with the same fd the shared spawn pipes
    /// the filter into (one seccomp plumbing, never a second).
    pub(crate) fn target_fd(&self) -> i32 {
        self.target_fd
    }
}

#[cfg(target_os = "linux")]
impl Drop for SeccompPipe {
    fn drop(&mut self) {
        // The read end is dup2'd into the child; close our copy.
        unsafe { libc::close(self.read_fd) };
    }
}

/// Shared per-run setup — the pieces both the batch and streaming paths need:
/// synthetic identity, a per-run cgroup scope, and the seccomp pipe. On the
/// streaming path this is MOVED into the executor's guard box so its Drop (cgroup
/// scope removal + seccomp fd close) outlives the child (DEC-F).
#[cfg(target_os = "linux")]
pub(crate) struct SandboxSetup {
    pub(crate) synthetic: SyntheticIdentity,
    pub(crate) cgroup_scope: Option<super::cgroup::CgroupScope>,
    pub(crate) seccomp_pipe: Option<SeccompPipe>,
}

#[cfg(target_os = "linux")]
impl SandboxSetup {
    /// Build the identity + cgroup scope + seccomp pipe for one run. Fails only
    /// on a hard identity/seccomp error; a cgroup-create failure degrades to
    /// rlimits-only (logged), never aborting the run.
    ///
    /// SECURITY: the seccomp gate runs FIRST, before any identity/cgroup/pipe
    /// work — when the filter cannot be built the run is REFUSED wholesale
    /// (503 `SANDBOX_UNAVAILABLE`) and nothing is created. `Disabled` is
    /// refused in every build; `NotLinked` (feature not compiled in) only in a
    /// release build — debug/dev builds stay unfiltered as always.
    pub(crate) fn prepare(
        state: &super::config::SandboxState,
        ctx: &SandboxContext,
        limits: &SandboxResourceLimits,
        caps: &HardeningCapabilities,
    ) -> Result<Self, AppError> {
        use super::cgroup::CgroupScope;
        require_filter(&caps.seccomp, RELEASE_BUILD)
            .map_err(|refusal| super::service::unavailable(refusal.message()))?;
        let synthetic = SyntheticIdentity::ensure(&state.workspace_root)?;
        let cgroup_scope = match &caps.cgroup {
            CgroupMode::Delegated(parent) => CgroupScope::create(parent, ctx.job_id, limits)
                .map_err(|e| {
                    tracing::warn!("cgroup scope creation failed: {e}; continuing without cgroup");
                    e
                })
                .ok(),
            CgroupMode::None => None,
        };
        // The gate above has decided the policy: `Disabled` never reaches here
        // (refused in every build) and `NotLinked` reaches here only in a
        // debug build. So the `None` arm means exactly "this debug build runs
        // unfiltered, as always" — and the match stays exhaustive so a future
        // `SeccompMode` variant can never silently regain a filter-free run.
        let seccomp_pipe = match &caps.seccomp {
            SeccompMode::Loaded(bpf) => Some(SeccompPipe::install(bpf.clone())?),
            SeccompMode::NotLinked | SeccompMode::Disabled => None,
        };
        Ok(Self { synthetic, cgroup_scope, seccomp_pipe })
    }
}

/// Spawn bwrap with an ALREADY-BUILT argv: the stdio/kill_on_drop/seccomp-dup2/
/// cgroup-attach plumbing every argv path shares. The stacked run seam
/// (`service::run_method_in_stack`) builds its argv through
/// `stack::build_stacked_bwrap_argv` and comes here — the ONE implementation of
/// the spawn mechanics, so a hardening change can never reach only one argv
/// path (INV-5 / TEST-02's no-second-copy proof).
///
/// `pin` is the CPU set (from [`super::cpu_pin`]) the child is pinned to; a
/// `None` or empty slice installs no pin (best-effort: `pin_command` ignores
/// the `sched_setaffinity` return, so a failed pin never stops a run).
#[cfg(target_os = "linux")]
pub(crate) fn spawn_argv_child(
    setup: &SandboxSetup,
    caps: &HardeningCapabilities,
    argv: Vec<String>,
    pin: Option<&[usize]>,
) -> Result<tokio::process::Child, AppError> {
    let mut cmd = Command::new(&caps.bwrap_path);
    cmd.args(&argv);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    if let Some(cpus) = pin.filter(|c| !c.is_empty()) {
        super::cpu_pin::pin_command(&mut cmd, cpus);
    }

    if let Some(pipe) = setup.seccomp_pipe.as_ref() {
        let source_fd = pipe.read_fd();
        let target_fd = pipe.target_fd();
        // SAFETY: dup2 + fcntl are async-signal-safe; no allocation / locks.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(source_fd, target_fd as RawFd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let flags = libc::fcntl(target_fd as RawFd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(target_fd as RawFd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let child = cmd.spawn().map_err(|e| {
        AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "BWRAP_SPAWN_FAILED",
            format!("failed to spawn bwrap: {e}"),
        )
    })?;

    if let Some(scope) = setup.cgroup_scope.as_ref() {
        if let Some(pid) = child.id() {
            if let Err(e) = scope.attach_pid(pid) {
                tracing::warn!("cgroup attach_pid({pid}) failed: {e}");
            }
        }
    }

    Ok(child)
}

/// Turn captured bytes into a lossy String with a truncation marker appended.
/// OS-independent (used by the result mapping + tests).
pub(crate) fn lossy_string_with_marker(buf: Vec<u8>, truncated: bool) -> String {
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        s.push_str(&format!("\n[output truncated at {OUTPUT_CAP_BYTES} bytes]\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::sandbox::types::{CgroupMode, SeccompMode};
    #[cfg(target_os = "linux")]
    use crate::modules::sandbox::types::{HostCapabilities, SeccompRefusal};
    use uuid::Uuid;

    fn caps(pid: PidNsMode) -> HardeningCapabilities {
        HardeningCapabilities {
            bwrap_path: PathBuf::from("/usr/bin/bwrap"),
            pid_namespace: pid,
            cgroup: CgroupMode::None,
            seccomp: SeccompMode::NotLinked,
        }
    }

    fn ctx() -> SandboxContext {
        SandboxContext {
            job_id: Uuid::nil(),
            workspace: PathBuf::from("/data/sandboxes/job"),
        }
    }

    fn argv(extra: &[ExtraMount], seccomp_fd: Option<i32>) -> Vec<String> {
        argv_fifo(extra, seccomp_fd, None)
    }

    fn argv_fifo(extra: &[ExtraMount], seccomp_fd: Option<i32>, fifo: Option<&str>) -> Vec<String> {
        build_bwrap_argv(
            &caps(PidNsMode::Strict),
            &ctx(),
            Path::new("/mnt/rootfs"),
            "echo hi",
            Path::new("/id/passwd"),
            Path::new("/id/group"),
            Path::new("/id/empty"),
            seccomp_fd,
            &SandboxResourceLimits::defaults(),
            extra,
            fifo,
        )
    }

    fn pos(a: &[String], needle: &str) -> Option<usize> {
        a.iter().position(|s| s == needle)
    }

    // TEST-7: the security-critical argv shape + ordering.
    #[test]
    fn argv_has_hardening_terminator_and_prlimit_tail() {
        let a = argv(&[], None);
        assert_eq!(a[0], "--clearenv", "clearenv must be first");
        assert!(a.contains(&"--unshare-user".to_string()));
        assert!(pos(&a, "--uid").is_some() && a[pos(&a, "--uid").unwrap() + 1] == "1001");
        // rootfs /usr bound read-only.
        let ub = pos(&a, "/usr").unwrap();
        assert_eq!(a[ub - 1], "/mnt/rootfs/usr");
        assert_eq!(a[ub - 2], "--ro-bind");
        // A `--` terminator precedes prlimit, and another precedes bash.
        let term_positions: Vec<usize> = a.iter().enumerate().filter(|(_, s)| *s == "--").map(|(i, _)| i).collect();
        assert!(term_positions.len() >= 2, "two -- terminators (before prlimit, before bash)");
        let prlimit = pos(&a, "/usr/bin/prlimit").unwrap();
        assert!(term_positions[0] < prlimit, "first -- precedes prlimit (CVE-2024-32462)");
        // bash tail.
        let bash = pos(&a, "/bin/bash").unwrap();
        assert_eq!(a[bash + 1], "-lc");
        assert_eq!(a[bash + 2], "echo hi");
        assert!(a.iter().any(|s| s == "--nproc=512"), "prlimit nproc from limits");
        assert!(a.iter().any(|s| s == "--core=0"));
        // No --seccomp when no fd passed.
        assert!(!a.contains(&"--seccomp".to_string()));
    }

    #[test]
    fn argv_seccomp_only_when_fd_present() {
        let a = argv(&[], Some(7));
        let sc = pos(&a, "--seccomp").expect("--seccomp present with fd");
        assert_eq!(a[sc + 1], "7");
        // --seccomp is before the first terminator.
        let first_term = pos(&a, "--").unwrap();
        assert!(sc < first_term, "seccomp is part of the hardening prefix");
    }

    // TEST-8: extra_mounts map to the right flag, before the terminator.
    #[test]
    fn extra_mounts_map_ro_and_rw() {
        let mounts = vec![
            ExtraMount { host_path: PathBuf::from("/host/matrix.mtx"), sandbox_path: "/inputs/matrix.mtx".into(), mode: MountMode::ReadOnly },
            ExtraMount { host_path: PathBuf::from("/host/out"), sandbox_path: "/outputs".into(), mode: MountMode::ReadWrite },
        ];
        let a = argv(&mounts, None);
        let ro = pos(&a, "/inputs/matrix.mtx").unwrap();
        assert_eq!(a[ro - 2], "--ro-bind-try");
        assert_eq!(a[ro - 1], "/host/matrix.mtx");
        let rw = pos(&a, "/outputs").unwrap();
        assert_eq!(a[rw - 2], "--bind");
        assert_eq!(a[rw - 1], "/host/out");
        // Both are before the first `--` terminator (cannot shadow hardening).
        let first_term = pos(&a, "--").unwrap();
        assert!(ro < first_term && rw < first_term);
    }

    // TEST-9: synthetic identity content + dotfile masks present in argv.
    #[test]
    fn synthetic_identity_and_dotfile_masks() {
        assert!(SYNTHETIC_PASSWD.starts_with("analyst:x:1001:1001:"));
        assert!(SYNTHETIC_GROUP.starts_with("analyst:x:1001:"));
        let a = argv(&[], None);
        for dotfile in DANGEROUS_DOTFILES {
            let target = format!("/home/analyst/{dotfile}");
            let p = pos(&a, &target).unwrap_or_else(|| panic!("{target} masked"));
            assert_eq!(a[p - 1], "/id/empty", "dotfile masked with the empty file");
            assert_eq!(a[p - 2], "--ro-bind");
        }
    }

    // TEST-24 (FB MEDIUM-1 + LOW-1 + HIGH-1 argv side): network is BLOCKED, the
    // /etc/ssl bind is narrowed to certs, and the host /proc is NEVER bound.
    #[test]
    fn argv_blocks_network_narrows_ssl_and_never_binds_host_proc() {
        let a = argv(&[], None);
        // MEDIUM-1: no network.
        assert!(a.contains(&"--unshare-net".to_string()), "network must be blocked");
        assert!(!a.contains(&"--share-net".to_string()), "must NOT --share-net");
        // HIGH-1: strict pid-ns owns its own /proc; host /proc is never dev-bound.
        assert!(a.contains(&"--unshare-pid".to_string()), "strict pid-ns");
        assert!(
            !a.windows(3).any(|w| w[0] == "--dev-bind" && w[1] == "/proc"),
            "must NEVER --dev-bind the host /proc (secret-exfil vector)"
        );
        // LOW-1: CA certs only, never a bare /etc/ssl (would expose /etc/ssl/private).
        assert!(a.contains(&"/etc/ssl/certs".to_string()), "certs bound");
        assert!(
            !a.windows(3).any(|w| w[0] == "--ro-bind-try" && w[2] == "/etc/ssl"),
            "no bare /etc/ssl destination bind"
        );
    }

    // TEST-3: progress FIFO — None is byte-identical; Some adds exactly one
    // `--bind <fifo> <path>` + the `TXR_PROGRESS_FIFO` setenv, before the `--`.
    #[test]
    fn progress_fifo_none_is_byte_identical_some_adds_bind() {
        let none = argv_fifo(&[], None, None);
        let baseline = argv(&[], None);
        assert_eq!(none, baseline, "None fifo → byte-identical argv");

        let with = argv_fifo(&[], None, Some("/host/run/fifo"));
        // Exactly one more --bind (the fifo) than the no-fifo case.
        let count_bind = |a: &[String]| a.iter().filter(|s| *s == "--bind").count();
        assert_eq!(count_bind(&with), count_bind(&none) + 1, "one extra --bind for the fifo");
        // The fifo bind maps the host path → the fixed sandbox path.
        let p = pos(&with, PROGRESS_FIFO_SANDBOX_PATH).expect("fifo dest present");
        assert_eq!(with[p - 1], "/host/run/fifo");
        assert_eq!(with[p - 2], "--bind");
        // The env is exported to the fixed path.
        let e = pos(&with, "TXR_PROGRESS_FIFO").expect("progress env present");
        assert_eq!(with[e + 1], PROGRESS_FIFO_SANDBOX_PATH);
        // All of it precedes the first `--` terminator (part of the prefix).
        let first_term = pos(&with, "--").unwrap();
        assert!(p < first_term && e < first_term, "fifo bind + env before the terminator");
    }

    // A stacked run checks ROOTFS_BIND_PATHS for symbolic links before bwrap runs, so the list must
    // name every path the argv takes from the rootfs: any argv word under the rootfs is the source
    // of a bind, and the sources are exactly the list, in order.
    #[test]
    fn rootfs_bind_paths_match_the_argv() {
        let a = argv(&[], Some(7));
        let mut found = Vec::new();
        for (i, word) in a.iter().enumerate() {
            if let Some(rel) = word.strip_prefix("/mnt/rootfs/") {
                assert!(
                    i >= 1 && matches!(a[i - 1].as_str(), "--ro-bind" | "--ro-bind-try"),
                    "{word} is not the source of a read-only bind"
                );
                found.push(rel.to_string());
            }
        }
        assert_eq!(found, ROOTFS_BIND_PATHS, "the rootfs paths the argv binds");
    }

    // THREAD_CAP_VARS must name every pool the per-run CPU budget caps: the
    // original BLAS/LAPACK + OpenMP trio keeps its pin order at the head, then
    // TensorFlow, numexpr, numba, loky (joblib), polars, rayon and R's pools
    // follow. Removing ANY one of them fails this test — a pool that sizes
    // itself by the VISIBLE cores is the 192-core "pthread_create() failed"
    // abort, so a drop from the list is a regression, not a simplification.
    #[test]
    fn thread_cap_vars_covers_every_budgeted_pool() {
        assert_eq!(THREAD_CAP_VARS[0], "OMP_NUM_THREADS", "original trio order pinned");
        assert_eq!(THREAD_CAP_VARS[1], "OPENBLAS_NUM_THREADS", "original trio order pinned");
        assert_eq!(THREAD_CAP_VARS[2], "MKL_NUM_THREADS", "original trio order pinned");
        for (var, pool) in [
            ("OMP_NUM_THREADS", "OpenMP"),
            ("OPENBLAS_NUM_THREADS", "OpenBLAS"),
            ("MKL_NUM_THREADS", "MKL"),
            ("TF_NUM_INTRAOP_THREADS", "TensorFlow intra-op pool"),
            ("TF_NUM_INTEROP_THREADS", "TensorFlow inter-op pool"),
            ("NUMEXPR_NUM_THREADS", "numexpr"),
            ("NUMEXPR_MAX_THREADS", "numexpr cap"),
            ("NUMBA_NUM_THREADS", "numba"),
            ("LOKY_MAX_CPU_COUNT", "loky (joblib)"),
            ("POLARS_MAX_THREADS", "polars"),
            ("RAYON_NUM_THREADS", "rayon"),
            ("MC_CORES", "R mclapply"),
            ("R_DATATABLE_NUM_THREADS", "R data.table"),
            ("OMP_THREAD_LIMIT", "OpenMP hard limit"),
        ] {
            assert!(
                THREAD_CAP_VARS.contains(&var),
                "THREAD_CAP_VARS must name {var} ({pool}): the CPU budget must cap this pool"
            );
        }
    }

    #[test]
    fn output_truncation_marker() {
        let s = lossy_string_with_marker(b"hello".to_vec(), true);
        assert!(s.contains("hello"));
        assert!(s.contains("[output truncated at"));
        let s2 = lossy_string_with_marker(b"ok".to_vec(), false);
        assert_eq!(s2, "ok");
    }

    // The seccomp gate at setup: a `Disabled` filter REFUSES the run with the
    // typed 503 `SANDBOX_UNAVAILABLE` carrying the refusal's sentence, and NOTHING
    // is created under the workspace root — not the synthetic identity, not a
    // cgroup scope (the refusal predates every creation).
    #[cfg(target_os = "linux")]
    #[test]
    fn prepare_refuses_disabled_seccomp_before_creating_anything() {
        let root = crate::modules::method_list::test_scratch::dir("sandbox", "prepare-disabled");
        let state = crate::modules::sandbox::config::SandboxState {
            workspace_root: root.clone(),
            staging_root: root.join("staging"),
            host_caps: HostCapabilities {
                bwrap_path: PathBuf::from("/usr/bin/bwrap"),
                cgroup: CgroupMode::None,
                seccomp: SeccompMode::Disabled,
            },
        };
        let caps = HardeningCapabilities {
            bwrap_path: PathBuf::from("/usr/bin/bwrap"),
            pid_namespace: PidNsMode::Strict,
            cgroup: CgroupMode::Delegated(root.join("cg")),
            seccomp: SeccompMode::Disabled,
        };
        let err = match SandboxSetup::prepare(&state, &ctx(), &SandboxResourceLimits::defaults(), &caps)
        {
            Err(e) => e,
            Ok(_) => panic!("a Disabled filter must refuse the run"),
        };
        assert_eq!(err.status_code(), 503, "{err}");
        assert_eq!(err.error_code(), "SANDBOX_UNAVAILABLE", "{err}");
        assert_eq!(err.to_string(), SeccompRefusal::Disabled.message(), "{err}");
        let created: Vec<String> = std::fs::read_dir(&root)
            .expect("read the workspace root")
            .map(|e| e.expect("read dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            created.is_empty(),
            "no identity/cgroup may be created on refusal, found: {created:?}"
        );
    }

    // `NotLinked` in a debug test build (`RELEASE_BUILD == false`) keeps
    // working exactly as before — the sandbox runs unfiltered. The release
    // behaviour (`NotLinked` + release) is pinned through `require_filter(..,
    // true)` in `types::tests`, which is what this same code path calls with
    // the compiled `RELEASE_BUILD` const.
    #[cfg(target_os = "linux")]
    #[test]
    fn prepare_succeeds_with_notlinked_in_a_debug_build() {
        let root = crate::modules::method_list::test_scratch::dir("sandbox", "prepare-notlinked");
        let state = crate::modules::sandbox::config::SandboxState {
            workspace_root: root.clone(),
            staging_root: root.join("staging"),
            host_caps: HostCapabilities {
                bwrap_path: PathBuf::from("/usr/bin/bwrap"),
                cgroup: CgroupMode::None,
                seccomp: SeccompMode::NotLinked,
            },
        };
        let setup = SandboxSetup::prepare(
            &state,
            &ctx(),
            &SandboxResourceLimits::defaults(),
            &caps(PidNsMode::Strict),
        )
        .expect("NotLinked in a debug test build must succeed as before");
        assert!(setup.seccomp_pipe.is_none(), "no filter is piped when NotLinked");
        assert!(
            root.join("identity").is_dir(),
            "the synthetic identity is still created for the unfiltered debug run"
        );
    }
}
