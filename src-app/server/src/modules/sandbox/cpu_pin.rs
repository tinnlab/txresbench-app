//! CPU affinity pinning for the Linux host runner.
//!
//! Mirrors `sdk/crates/sandbox-guest-agent/src/cpu_pin.rs` (the WSL agent's
//! pinning), but for the HOST: the server reads its OWN
//! `sched_getaffinity` — so a container/cpuset limit is respected and the
//! visible CPU count equals the budget — resolves CPU slots to real CPUs, and
//! pins the bwrap child to them before exec, so bwrap and everything the
//! method starts inherit that CPU set (nproc, `sched_getaffinity`,
//! TensorFlow/OpenMP sizing all see the run's budget, not the server's cores).
//!
//! The host sends nothing here: the slot allocator ([`super::cpu_slots`],
//! DEC-12) is process-local and the slot→CPU mapping happens on the server,
//! unlike WSL where the agent does it (WSL has its own CPU numbering).

/// Resolve CPU slots against the server's allowed CPUs. Slot `s` maps to
/// `allowed[s % allowed.len()]`; the result is deduplicated and sorted
/// ascending. An empty `allowed` or an empty `slots` gives an empty vec
/// (no pinning).
pub fn pin_cpus_for(slots: &[u32], allowed: &[usize]) -> Vec<usize> {
    if allowed.is_empty() || slots.is_empty() {
        return Vec::new();
    }
    let mut cpus: Vec<usize> = slots
        .iter()
        .map(|&s| allowed[s as usize % allowed.len()])
        .collect();
    cpus.sort_unstable();
    cpus.dedup();
    cpus
}

/// Decide what a run should be pinned to, if anything. `None` when `allowed`
/// is empty (the mask could not be read — the host runner logs a warning and
/// keeps the run unpinned), when `slots` is empty (`pin_cpus_for` returns no
/// CPUs, so there is nothing to pin), and when the pin would cover EVERY
/// allowed CPU (the child inherits that mask anyway, so the `pre_exec` would
/// change nothing). Otherwise `Some` of the sorted distinct CPUs
/// [`pin_cpus_for`] resolves.
#[cfg(target_os = "linux")]
pub(crate) fn pin_for_run(slots: &[u32], allowed: &[usize]) -> Option<Vec<usize>> {
    let pin = pin_cpus_for(slots, allowed);
    if pin.is_empty() || pin.len() == allowed.len() {
        None
    } else {
        Some(pin)
    }
}

/// The server's own allowed CPUs — its `sched_getaffinity(0, ...)` — as an
/// ascending list, one entry per CPU in the mask. Empty on failure: pinning is
/// best-effort, and a run must never fail because the CPU mask could not be
/// read — the host runner logs a warning and continues unpinned.
#[cfg(target_os = "linux")]
pub fn allowed_cpus() -> Vec<usize> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: `set` is a valid, all-zero (empty) cpu_set_t; `sched_getaffinity`
    // writes exactly `size` bytes over it on success, and on failure (rc < 0)
    // the set is never read.
    let rc = unsafe { libc::sched_getaffinity(0, size, &mut set) };
    if rc < 0 {
        return Vec::new();
    }
    let mut cpus = Vec::new();
    for cpu in 0..libc::CPU_SETSIZE as usize {
        // SAFETY: `cpu < CPU_SETSIZE`, the domain `CPU_ISSET` is defined on.
        if unsafe { libc::CPU_ISSET(cpu, &set) } {
            cpus.push(cpu);
        }
    }
    cpus
}

/// Make the command's child run on exactly `cpus`: builds the `cpu_set_t`
/// (zeroed, then one bit per CPU) BEFORE spawn and installs a `pre_exec`
/// closure that sets the child's affinity between fork and exec. A cmd may
/// already carry a pre_exec (e.g. the seccomp fd); closures run in order.
#[cfg(target_os = "linux")]
pub(crate) fn pin_command(cmd: &mut tokio::process::Command, cpus: &[usize]) {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a valid, fully initialized cpu_set_t; `CPU_ZERO`
    // clears it and every `CPU_SET` uses `cpu < CPU_SETSIZE`, the domain
    // `CPU_ZERO`/`CPU_SET` are defined on.
    unsafe {
        libc::CPU_ZERO(&mut set);
        for &cpu in cpus {
            // A CPU at or past CPU_SETSIZE cannot be represented; skip it.
            // (Callers only pass CPUs from `allowed_cpus()`, all under it.)
            if cpu < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(cpu, &mut set);
            }
        }
    }
    // SAFETY: the closure runs in the child, between fork and exec: only
    // async-signal-safe code may run there, and it makes exactly one syscall
    // — no allocation, no logging. The `sched_setaffinity` return value is
    // deliberately ignored: a failure leaves the child unpinned, and pinning
    // is a resource control that must never stop a run.
    unsafe {
        cmd.pre_exec(move || {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
            Ok(())
        });
    }
}

/// Parse the `Cpus_allowed_list` line of `/proc/<pid>/status` — ranges like
/// `0-3,8,10-11` — into an ascending CPU list. Test-only.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn parse_cpus_allowed_list(text: &str) -> Vec<usize> {
    let line = text
        .lines()
        .find(|l| l.starts_with("Cpus_allowed_list:"))
        .expect("Cpus_allowed_list present");
    let list = line.split_once(':').map(|(_, rest)| rest.trim()).unwrap_or_default();
    let mut cpus = Vec::new();
    for part in list.split(',') {
        if part.is_empty() {
            continue;
        }
        if let Some((lo, hi)) = part.split_once('-') {
            let lo: usize = lo.parse().expect("range start is a number");
            let hi: usize = hi.parse().expect("range end is a number");
            cpus.extend(lo..=hi);
        } else {
            cpus.push(part.parse().expect("cpu is a number"));
        }
    }
    cpus
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_cpus_for_maps_slots_wraps_and_dedupes() {
        // Slots are indices into `allowed`, not CPU numbers.
        assert_eq!(pin_cpus_for(&[0, 1], &[4, 5, 6, 7]), vec![4, 5]);
        // A slot at/past `allowed.len()` wraps (slot 2 → allowed[0]).
        assert_eq!(pin_cpus_for(&[2, 3], &[0, 1]), vec![0, 1]);
        // Wrapping + duplicates are deduped and sorted ascending.
        assert_eq!(pin_cpus_for(&[1, 2, 3], &[0, 1]), vec![0, 1]);
        // No slots or no allowed CPUs: no pinning.
        assert!(pin_cpus_for(&[], &[1, 2, 3]).is_empty());
        assert!(pin_cpus_for(&[0, 1], &[]).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pin_for_run_decides_whether_and_what_to_pin() {
        // Slots [0, 1] over a 4-CPU allowed set pin to the first two CPUs only.
        assert_eq!(pin_for_run(&[0, 1], &[4, 5, 6, 7]), Some(vec![4, 5]));
        // Slots covering every allowed CPU: pinning changes nothing -> None.
        assert_eq!(pin_for_run(&[0, 1, 2, 3], &[4, 5, 6, 7]), None);
        // One allowed CPU: any non-empty pin covers it -> None.
        assert_eq!(pin_for_run(&[0], &[4]), None);
        // Empty allowed (mask unreadable): no pinning.
        assert_eq!(pin_for_run(&[0, 1], &[]), None);
        // Empty slots: nothing to pin.
        assert_eq!(pin_for_run(&[], &[4, 5, 6, 7]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn allowed_cpus_is_ascending_and_matches_proc_self_status() {
        let cpus = allowed_cpus();
        assert!(!cpus.is_empty(), "the test process must run on at least one CPU");
        assert!(cpus.windows(2).all(|w| w[0] < w[1]), "strictly ascending: {cpus:?}");
        assert!(cpus.iter().all(|&c| c < libc::CPU_SETSIZE as usize), "{cpus:?}");
        let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status readable");
        assert_eq!(cpus, parse_cpus_allowed_list(&status), "matches Cpus_allowed_list");
    }

    #[cfg(target_os = "linux")]
    async fn run_pinned(cpus: &[usize]) -> Vec<usize> {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "grep Cpus_allowed_list /proc/self/status"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        pin_command(&mut cmd, cpus);
        let out = cmd.output().await.expect("sh runs");
        assert!(out.status.success(), "sh failed: {}", String::from_utf8_lossy(&out.stderr));
        parse_cpus_allowed_list(&String::from_utf8_lossy(&out.stdout))
    }

    /// The pin plumbs into the same `Command` pre_exec `spawn_argv_child`
    /// installs: the child's visible allowed set is exactly the chosen CPU.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pin_command_pins_the_child_to_the_chosen_cpu() {
        let allowed = allowed_cpus();
        assert!(!allowed.is_empty(), "the test process must run on at least one CPU");
        // Skip gracefully when there is ONE allowed CPU: pinning cannot be
        // distinguished from the inherited mask (both are that one CPU).
        if allowed.len() < 2 {
            return;
        }
        let cpus = vec![allowed[0]];
        assert_eq!(run_pinned(&cpus).await, cpus, "the child is pinned to exactly the chosen CPU");
    }
}
