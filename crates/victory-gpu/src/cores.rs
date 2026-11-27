//! Which processors our own threads run on, where a processor has two kinds
//! of cores. `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this).

/// The system's processor sets of group 0: each one's id and its efficiency
/// class (higher is faster).
fn cpu_sets() -> Vec<(u32, u8)> {
    cpu_sets_with_cores().into_iter().map(|(id, class, _)| (id, class)).collect()
}

/// [`cpu_sets`], and the core each set is a thread of.
fn cpu_sets_with_cores() -> Vec<(u32, u8, u8)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((set.Id, set.EfficiencyClass, set.CoreIndex));
        }
        at += info.Size as usize;
    }
    sets
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_of(sets: &[(u32, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let fast: Vec<u32> = sets.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
    if fast.len() == sets.len() { Vec::new() } else { fast }
}

/// `VICTORY_FAST_CORES`: 0: no thread asks; 1: the threads a frame waits for
/// one by one; 2 (the default): the threads they share their work with too;
/// 3: those that work beside the rest as well (lists translated, descriptors
/// made): more threads by then than the fast cores run at a time, while the
/// slow ones stood idle.
fn stage() -> u32 {
    static STAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *STAGE.get_or_init(|| std::env::var("VICTORY_FAST_CORES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2))
}

/// Asks the system to run the calling thread, which a frame waits for, on
/// the fast cores only, where the processor has two kinds. That fork's submit
/// thread was found on a slow one in 1,529 looks of 24,021. (A selection of
/// processors is a preference the scheduler keeps unless nothing of it is
/// free.) The title's threads are not asked for.
pub(crate) fn keep_on_fast_cores(what: &str) {
    ask(what, 1);
}

/// [`keep_on_fast_cores`] for one of the threads a submission's preparing or
/// a landing shares its work with.
pub(crate) fn keep_helper_on_fast_cores(what: &str) {
    ask(what, 2);
}

/// [`keep_on_fast_cores`] for one of many threads whose work is ahead of what
/// a frame waits for.
pub(crate) fn keep_many_on_fast_cores(what: &str) {
    ask(what, 3);
}

/// The priority our own threads that a frame waits for, and those they share
/// their work with, run at (`VICTORY_HELPER_PRIORITY=<n>`, a thread priority
/// from -2 to 2; not given: as made, normal, the submitting thread above
/// normal). A frame's timeline in the first gameplay area (run timeline,
/// 2026-11-26) had such threads woken and not running yet for 4-11 ms of its
/// chain: the listing threads up to 5.4 ms at a time, while the title's own
/// workers held every processor.
fn helper_priority() -> Option<i32> {
    static PRIORITY: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *PRIORITY.get_or_init(|| {
        std::env::var("VICTORY_HELPER_PRIORITY").ok().and_then(|v| v.trim().parse::<i32>().ok()).map(|p| p.clamp(-2, 2))
    })
}

/// Where our threads are asked to run: the fast sets for the threads kept on
/// them, how many sets there are, and the one set of the submitting thread's
/// own core, if it has one ([`alone_on`]).
struct Plan {
    fast: Vec<u32>,
    of: usize,
    alone: Option<u32>,
}

/// Whether the submitting thread has a physical core to itself
/// (`VICTORY_SUBMIT_CORE=1`; off unless given).
///
/// A frame is as long as that thread's work for it (i9-13900K, RTX 4090: the
/// thread worked 34.4 ms of a 34.5 ms frame, run F25 of 2026-11-27), and some
/// seventeen threads of ours are asked onto the eight fast cores' sixteen
/// processors, the title's own beside them: the second processor of its core
/// is another busy thread's most of the time, and two threads on one core
/// each run at well under the speed of one alone. With the switch one fast
/// core is taken out of what the process's threads run on by default and out
/// of what the others of ours are kept on, and the submitting thread runs on
/// one of its processors; the other is left idle.
fn submit_core() -> bool {
    std::env::var_os("VICTORY_SUBMIT_CORE").is_some_and(|v| v == "1")
}

/// Of `sets` (id, class, core): the sets of the last core of the fastest
/// class (of all, if they are alike), if other cores are left.
fn alone_on(sets: &[(u32, u8, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let Some(core) = sets.iter().filter(|c| c.1 == best).map(|c| c.2).max() else { return Vec::new() };
    let taken: Vec<u32> = sets.iter().filter(|c| c.2 == core).map(|c| c.0).collect();
    if taken.len() == sets.len() { Vec::new() } else { taken }
}

fn plan() -> &'static Plan {
    static PLAN: std::sync::OnceLock<Plan> = std::sync::OnceLock::new();
    PLAN.get_or_init(|| {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
        let sets = cpu_sets_with_cores();
        let plain: Vec<(u32, u8)> = sets.iter().map(|&(id, class, _)| (id, class)).collect();
        let mut fast = fast_of(&plain);
        let mut alone = None;
        if submit_core() {
            let taken = alone_on(&sets);
            if let Some(&first) = taken.first() {
                let rest: Vec<u32> = sets.iter().map(|c| c.0).filter(|id| !taken.contains(id)).collect();
                // SAFETY: our own process and a list of the system's own set ids.
                let ok = unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), rest.as_ptr(), rest.len() as u32) };
                if ok == 0 {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "a core could not be kept for the submitting thread (VICTORY_SUBMIT_CORE)");
                } else {
                    fast.retain(|id| !taken.contains(id));
                    alone = Some(first);
                    tracing::info!(kept = taken.len(), others = rest.len(), "one fast core is kept for the submitting thread: the process's other threads run on the rest (VICTORY_SUBMIT_CORE=1)");
                }
            }
        }
        Plan { fast, of: sets.len(), alone }
    })
}

/// Has the plan made before the title's threads start, so that they run on
/// what it leaves them from the first.
pub(crate) fn plan_early() {
    if submit_core() {
        plan();
    }
}

fn ask(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, SetThreadSelectedCpuSets};
    if let Some(priority) = helper_priority() {
        // SAFETY: this thread's own priority.
        let set = unsafe { SetThreadPriority(GetCurrentThread(), priority) } != 0;
        tracing::debug!(what, priority, set, "the thread's priority (VICTORY_HELPER_PRIORITY)");
    }
    if stage() < from {
        return;
    }
    let Plan { fast, of, alone } = plan();
    if what == "victory-submit"
        && let Some(id) = alone
    {
        // SAFETY: our own thread and one of the system's own set ids.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), id, 1) };
        if ok == 0 {
            tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be given a core of its own");
        } else {
            tracing::info!(what, set = *id, "the thread has a fast core of its own (VICTORY_SUBMIT_CORE=1)");
        }
        return;
    }
    // All alike (or nothing known): nothing to ask for.
    if fast.is_empty() {
        return;
    }
    // SAFETY: our own thread and a list of the system's own set ids.
    let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), fast.as_ptr(), fast.len() as u32) };
    if ok == 0 {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on the fast cores");
    } else {
        tracing::info!(what, fast = fast.len(), of, "the thread is kept on the fast cores (VICTORY_FAST_CORES=0: not)");
    }
}

/// Whether the threads the submitting thread waits for run at its priority
/// (`VICTORY_HELPER_PRIORITY`, on unless `0`; `VICTORY_AB` can flip it while
/// the title runs): above normal, ahead of the title's threads and of the
/// threads that translate lists. They are the threads that spread its work
/// (`shadow::wide`, the pools of `land`), the one that makes the heaps'
/// records and the one that passes over the heap's views beside the lists.
///
/// On a processor with six cores (i5-12400F, 12 threads) the title's threads
/// and eight translating lists kept every core busy, and the submitting
/// thread (above normal since `queue::behind`) stood waiting for helpers at
/// normal priority that were not running. Measured with `VICTORY_AB` in one
/// run (run10, Series S at 540p, medians of 5-second windows in the world,
/// off / on): 8.6 / 9.6 fps, refreshes 23.1 / 17.6 ms a frame, waiting for
/// the heaps' records 6.2 / 2.5 ms, the card idle behind the submitting
/// thread 24.7 / 13.2 ms. Lowering the translating threads below normal as
/// well made each list call about 5 % slower, with no clear gain of its own.
fn helpers_raised() -> bool {
    crate::toggled!("VICTORY_HELPER_PRIORITY")
}

/// A helper's priority ([`helpers_raised`]). [`Self::keep`] is called before
/// each piece of work; it asks the system only when the switch has changed.
pub(crate) struct Priority {
    applied: Option<bool>,
}

impl Priority {
    pub(crate) fn new() -> Self {
        let mut priority = Self { applied: None };
        priority.keep();
        priority
    }

    pub(crate) fn keep(&mut self) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        let on = helpers_raised();
        if self.applied == Some(on) {
            return;
        }
        let priority = if on { THREAD_PRIORITY_ABOVE_NORMAL } else { THREAD_PRIORITY_NORMAL };
        // SAFETY: our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
        self.applied = Some(on);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
        assert_eq!(fast_of(&[(256, 1), (257, 1), (258, 0)]), [256, 257]);
        assert!(fast_of(&[(256, 0), (257, 0)]).is_empty());
        assert!(fast_of(&[]).is_empty());
        assert!(!cpu_sets().is_empty());
        std::thread::spawn(|| keep_on_fast_cores("test")).join().unwrap();
    }

    #[test]
    fn the_core_kept_alone_is_the_last_of_the_fast_ones() {
        // Two fast cores of two threads each, two slow cores.
        let sets = [(256, 1, 0), (257, 1, 0), (258, 1, 2), (259, 1, 2), (260, 0, 4), (261, 0, 5)];
        assert_eq!(alone_on(&sets), [258, 259]);
        // All alike: the last core.
        assert_eq!(alone_on(&[(256, 0, 0), (257, 0, 0), (258, 0, 2), (259, 0, 2)]), [258, 259]);
        // One core only: nothing is left for the others.
        assert!(alone_on(&[(256, 0, 0), (257, 0, 0)]).is_empty());
        assert!(alone_on(&[]).is_empty());
    }
}
