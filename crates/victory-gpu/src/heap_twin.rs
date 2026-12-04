//! The title's graphics heap as private memory with a write-only twin in the
//! card's memory (`VICTORY_HEAP_TWIN=1`; experimental, off by default).
//!
//! Off, nothing here runs: the heap is reserved and mapped as before, and
//! every function below returns at its first line ([`active`] is false).
//!
//! On, for a build whose heap is known (`victory-game`'s `GraphicsHeap`,
//! given by [`set_layout`]), `xmem` makes the title's graphics heap one block
//! of plain private memory below 4 GiB that the kernel watches for writes,
//! committed at once, instead of views of a section that are tracked by page
//! traps. The title's later splits and page mappings in it are answered
//! without doing anything. Its parts after the first two (the transient
//! pool, the per-frame arenas and the constant heaps, which shaders read and
//! write through one view of all of it) get a twin of the same size in the
//! card's memory the CPU maps (a GPU upload heap), at the same offsets.
//! Title buffers and windows there are placed in the twin
//! (`crate::port::place_in`): the card reads and writes the twin, the CPU's
//! side stays the title's own memory, and draws ask for no refresh of it.
//! Before each host submission the 4 KiB parts the CPU wrote since the last
//! one are copied up ([`sync`]): one write-only stream, the CPU never reads
//! the card's memory. A thread of ours ([`ahead`]) does the same as the
//! title submits, so that most of our submissions find their part done.
//!
//! Measured by the change's author on an RTX 5080 / i9-13900K: a frame of
//! 71 ms became 59 ms on the Series X profile at 1440p; as views of a section
//! the heap took about 87,000 write faults on the title's threads per 10 s
//! and about 600 blocks guarded again a frame.
//!
//! Known risks, the assumptions the twin relies on (a run that breaks one
//! shows a wrong picture, not a crash):
//! 1. The title does not rewrite bytes a list it submitted still reads (the
//!    console's rule, which our fences keep while every submission is
//!    waited for). Our submissions run a dozen of the title's behind; a sync
//!    for one of them copies what the title wrote since, newer than what
//!    that list was recorded against.
//! 2. A 4 KiB part the CPU writes holds no bytes that shaders wrote and that
//!    are read later: the CPU's part is copied over them.
//! 3. Nothing on the CPU needs what shaders wrote in the heap: it stays in
//!    the twin and is never copied back.
//! 4. The heap's physical pages from the title are left unused, its
//!    placeholder splits and joins and its page mappings do nothing
//!    (`xmem`): the title must not rely on two views of the same pages in it.
//! 5. The host device exists when the title reserves the heap (it is made
//!    then if not), and the driver offers GPU upload heaps (a resizable BAR).
//!    Without either the heap is still private memory, and its copies are
//!    made as for any other memory.
//! 6. The twin's 174 MB of the card's memory are not counted by the card
//!    budget (`crate::cardledger`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

/// `VICTORY_HEAP_TWIN=1`, read once (not switched while the title runs: the
/// heap is made once).
pub(crate) fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_TWIN").is_some_and(|v| v == "1"))
}

/// The known build's graphics heap: how the title asks for it, and the bytes
/// of its first parts, which get no twin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) total: usize,
    pub(crate) prefix: usize,
    pub(crate) kind: u32,
}

static LAYOUT: OnceLock<Layout> = OnceLock::new();

/// The heap of the build that runs (before the title does).
pub(crate) fn set_layout(layout: Layout) {
    let _ = LAYOUT.set(layout);
}

/// The heap to make private: when asked for and the build's heap is known.
pub(crate) fn wanted() -> Option<Layout> {
    if !asked() {
        return None;
    }
    LAYOUT.get().copied()
}

struct Twin {
    /// Title memory `[start, end)`.
    start: usize,
    end: usize,
    /// The twin mapped for the CPU (written, never read).
    mapped: usize,
    // (Read by the constant buffer views of `VICTORY_CBV_ALIGN`.)
    #[allow(dead_code)]
    buffer: ID3D12Resource,
    #[allow(dead_code)]
    gpu: u64,
    heap: ID3D12Heap,
    /// Of each [`CHUNK`]: whether the card reads it (a title buffer or a
    /// constant buffer is placed there, [`note_used`]). Only those are asked
    /// about and kept up to date; the kernel keeps the others' written pages
    /// until they are.
    used: Vec<AtomicBool>,
    /// Of each chunk: the asking (`crate::watch`) up to which the twin holds
    /// the CPU's writes.
    after: Mutex<Vec<u64>>,
}

// SAFETY: D3D12 objects are free-threaded; `mapped` is an address.
unsafe impl Send for Twin {}
// SAFETY: as above.
unsafe impl Sync for Twin {}

/// The unit the twin keeps up to date (2 MiB: asking the kernel about the
/// whole heap at once took about a millisecond, measured by the change's
/// author on an RTX 5080 / i9-13900K).
const CHUNK: usize = 2 << 20;
/// Chunks one piece of a sync holds at most (32 MiB): the pieces go to
/// threads of ours, each asked of the kernel and copied up on its own.
const PIECE: usize = 16;

static TWIN: OnceLock<Twin> = OnceLock::new();
/// The twin's `[start, end)` for the quick look on hot paths (end 0: none).
static RANGE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The twin's `[start, end)` of title memory (end 0: none).
pub(crate) fn range() -> [u64; 2] {
    [RANGE[0].load(Relaxed), RANGE[1].load(Relaxed)]
}

/// Since the last line: syncs, 4 KiB parts copied, microseconds, askings the
/// kernel could not answer, microseconds of them asking; syncs left out
/// (covered); 0; syncs that found theirs covered once they had the lock;
/// syncs ahead, their microseconds.
static STATS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Whether the twin is made.
#[inline]
pub(crate) fn active() -> bool {
    RANGE[1].load(Relaxed) != 0
}

/// Whether `[at, at + len)` lies in `[start, end)`.
#[inline]
fn inside(start: u64, end: u64, at: u64, len: u64) -> bool {
    end != 0 && at >= start && at.checked_add(len).is_some_and(|e| e <= end)
}

/// The twin holding `[at, at + len)`.
#[inline]
fn of(at: u64, len: u64) -> Option<&'static Twin> {
    if !inside(RANGE[0].load(Relaxed), RANGE[1].load(Relaxed), at, len) {
        return None;
    }
    TWIN.get()
}

/// Whether `[at, at + len)` lies in the twinned memory.
#[inline]
pub(crate) fn contains(at: u64, len: u64) -> bool {
    active() && inside(RANGE[0].load(Relaxed), RANGE[1].load(Relaxed), at, len)
}

/// The first byte of the twinned memory, if it holds `at`.
pub(crate) fn start_of(at: u64) -> Option<u64> {
    contains(at, 1).then(|| RANGE[0].load(Relaxed))
}

/// The title's heap is private memory at `[at, at + len)` (`xmem`): the twin
/// of its parts after the layout's prefix is made.
pub(crate) fn heap_private(at: usize, len: usize) {
    let Some(layout) = wanted() else { return };
    if len <= layout.prefix {
        return;
    }
    if let Err(why) = make(at + layout.prefix, at + len) {
        tracing::warn!(why, "no twin of the title's graphics heap: its copies are made as for other memory (VICTORY_HEAP_TWIN)");
    }
}

fn make(start: usize, end: usize) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    if !host.mapped_card_memory() {
        return Err("the driver has no GPU upload heaps".into());
    }
    if !crate::watch::can_track(start, end, false) {
        return Err("the kernel does not watch its writes".into());
    }
    let len = end - start;
    // (A heap's memory starts zeroed, as the title's fresh memory is.)
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: len as u64,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    unsafe { host.device.CreateHeap(&desc, &mut heap) }.map_err(|e| format!("no GPU upload heap of {} MB: {e}", len >> 20))?;
    let heap = heap.ok_or("no heap")?;
    let buffer = place_plain(&host.device, &heap, 0, len as u64).map_err(|e| format!("no buffer: {e}"))?;
    let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
    let none = D3D12_RANGE { Begin: 0, End: 0 };
    // SAFETY: a live buffer in a CPU-visible heap.
    unsafe { buffer.Map(0, Some(&none), Some(&mut data)) }.map_err(|e| format!("not mapped: {e}"))?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    crate::host::name(&buffer, || format!("twin of the title's graphics heap {start:#x}+{len:#x}"));
    let chunks = len.div_ceil(CHUNK);
    let twin = Twin {
        start,
        end,
        mapped: data as usize,
        buffer,
        gpu,
        heap,
        used: (0..chunks).map(|_| AtomicBool::new(false)).collect(),
        after: Mutex::new(vec![0; chunks]),
    };
    if TWIN.set(twin).is_err() {
        return Err("a twin is made already".into());
    }
    RANGE[0].store(start as u64, SeqCst);
    RANGE[1].store(end as u64, SeqCst);
    ahead();
    tracing::info!(
        start = format_args!("{start:#x}"),
        mb = len >> 20,
        gpu = format_args!("{gpu:#x}"),
        "the title's graphics heap: a twin in the card's memory, written by the CPU before submissions (VICTORY_HEAP_TWIN)"
    );
    Ok(())
}

/// The title's submissions, counted ([`title_submits`]), and the count when
/// the last complete sync began: what the title wrote before a submission
/// counted up to it is in the twin.
static SEQ: AtomicU64 = AtomicU64::new(0);
static SYNCED: AtomicU64 = AtomicU64::new(0);

/// The title submits `lists`: each host list is stamped with the count, so
/// that its host submission knows whether a sync since covered what the
/// title wrote before it.
pub(crate) fn title_submits(lists: &[crate::object::This]) {
    if !active() {
        return;
    }
    let seq = SEQ.fetch_add(1, SeqCst) + 1;
    WAKE.1.notify_one();
    // (Lists translated by threads of ours, `VICTORY_THIN`, have no host list
    // yet: their recordings take the count, [`stamp`].)
    for &l in lists {
        if let Some(host) = crate::list::host_list_held(l) {
            host.twin_seq.store(seq, SeqCst);
        }
    }
}

/// The count of the title's submissions now (0: no twin), for a recording
/// submitted just now ([`title_submits`] counted it).
pub(crate) fn stamp() -> u64 {
    if active() { SEQ.load(SeqCst) } else { 0 }
}

/// Steps of ours wrote title memory since the last sync, maybe in the twin.
static OURS: AtomicBool = AtomicBool::new(false);

/// A step of ours wrote `len` bytes of title memory at `at` (`len` of
/// `usize::MAX`: somewhere): the next sync is not left out.
pub(crate) fn ours(at: usize, len: usize) {
    if active() && (len == usize::MAX || contains(at as u64, len as u64)) {
        OURS.store(true, SeqCst);
    }
}

/// The count a host submission of `runs` needs covered: the latest of their
/// stamps (0: unknown, a sync is made).
pub(crate) fn needed(runs: &[&crate::host::HostList]) -> u64 {
    if !active() {
        return 0;
    }
    runs.iter().map(|r| r.twin_seq.load(SeqCst)).max().unwrap_or(0)
}

/// Whether a sync can be left out: none of our steps wrote since, the
/// submission's stamp is known and a sync begun after it was complete.
fn covered(ours: bool, needed: u64, synced: u64) -> bool {
    !ours && needed != 0 && synced >= needed
}

/// Before a host submission that needs `needed` ([`needed`]): the 4 KiB
/// parts of twinned memory the CPU wrote since the last sync are copied up,
/// unless a sync begun after the title submitted them covered it.
pub(crate) fn sync(needed: u64) {
    if !active() {
        return;
    }
    let ours = OURS.swap(false, SeqCst);
    if covered(ours, needed, SYNCED.load(SeqCst)) {
        STATS[5].fetch_add(1, Relaxed);
        return;
    }
    let started = std::time::Instant::now();
    // One sync at a time: the one ahead ([`ahead`]) may be covering these.
    let _one = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if covered(ours, needed, SYNCED.load(SeqCst)) {
        STATS[7].fetch_add(1, Relaxed);
    } else {
        sync_all(true);
        STATS[0].fetch_add(1, Relaxed);
    }
    STATS[2].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
}

/// One sync at a time.
static SYNC_LOCK: Mutex<()> = Mutex::new(());
/// Wakes [`ahead`] when the title submits.
static WAKE: (Mutex<()>, std::sync::Condvar) = (Mutex::new(()), std::sync::Condvar::new());

/// The twin brought up to date; `parallel`: by threads of ours. False if
/// the kernel could not answer for some of it.
fn sync_all(parallel: bool) -> bool {
    // (Taken before the kernel is asked: what the title wrote before these
    // submissions is in its answer.)
    let seq = SEQ.load(SeqCst);
    let Some(t) = TWIN.get() else { return true };
    let all = sync_one(t, parallel);
    if all {
        SYNCED.fetch_max(seq, SeqCst);
    }
    all
}

/// A thread of ours syncing the twin as the title submits, ahead of our
/// submissions (which run a dozen of the title's behind): those then find
/// theirs covered ([`sync`]).
fn ahead() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-heap-twin".into()).spawn(|| {
            loop {
                {
                    let mut g = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
                    while SEQ.load(SeqCst) <= SYNCED.load(SeqCst) {
                        g = WAKE.1.wait_timeout(g, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
                    }
                }
                let started = std::time::Instant::now();
                let all = {
                    let _one = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    sync_all(false)
                };
                STATS[8].fetch_add(1, Relaxed);
                STATS[9].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
                // (The kernel did not answer: not again at once, the
                // submissions' own syncs ask in the meantime.)
                if !all {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        });
    });
}

/// The chunks of a twin from `start` with `chunks` of them that hold
/// `[at, at + len)` (a `len` of 0 counts as one byte), as `first..=last`.
fn chunk_span(start: usize, chunks: usize, at: usize, len: usize) -> (usize, usize) {
    let len = len.max(1);
    let first = (at - start) / CHUNK;
    let last = ((at + len - 1 - start) / CHUNK).min(chunks - 1);
    (first, last)
}

/// The card reads `[at, at + len)` from now on: its chunks are kept up to
/// date.
pub(crate) fn note_used(at: u64, len: u64) {
    let Some(t) = of(at, len.max(1)) else { return };
    let (first, last) = chunk_span(t.start, t.used.len(), at as usize, len as usize);
    for used in &t.used[first..=last] {
        used.store(true, SeqCst);
    }
}

/// The runs of used chunks among `n` (`used(c)`), cut at `most` chunks each
/// (`None`: not cut), as `(first, end)`.
fn pieces(n: usize, used: impl Fn(usize) -> bool, most: Option<usize>) -> Vec<(usize, usize)> {
    let mut pieces = Vec::new();
    let mut c = 0;
    while c < n {
        if !used(c) {
            c += 1;
            continue;
        }
        let first = c;
        while c < n && most.is_none_or(|m| c - first < m) && used(c) {
            c += 1;
        }
        pieces.push((first, c));
    }
    pieces
}

/// Notes in `after` the askings the pieces were brought up to (0: the
/// kernel did not answer, left as it was); whether all were.
fn advance(after: &mut [u64], pieces: &[(usize, usize)], done: &[u64]) -> bool {
    let mut all = true;
    for (&(first, end), &now) in pieces.iter().zip(done) {
        match now {
            0 => all = false,
            now => after[first..end].iter_mut().for_each(|a| *a = now),
        }
    }
    all
}

/// [`sync`] of the twin, run by run of used chunks; false if the kernel
/// could not answer for some of it.
fn sync_one(t: &Twin, parallel: bool) -> bool {
    let mut after = t.after.lock().unwrap_or_else(|e| e.into_inner());
    let pieces = pieces(t.used.len(), |c| t.used[c].load(SeqCst), parallel.then_some(PIECE));
    let done: Vec<AtomicU64> = pieces.iter().map(|_| AtomicU64::new(0)).collect();
    let seen: &[u64] = &after;
    let one = |k: usize| {
        let (first, end) = pieces[k];
        let since = seen[first..end].iter().copied().min().unwrap_or(0);
        let (from, to) = (t.start + first * CHUNK, (t.start + end * CHUNK).min(t.end));
        if let Some(now) = sync_run(t, from, to, since) {
            done[k].store(now, SeqCst);
        }
    };
    if parallel && pieces.len() > 1 {
        crate::land::each_view(false, pieces.len(), &one);
    } else {
        (0..pieces.len()).for_each(one);
    }
    let done: Vec<u64> = done.iter().map(|d| d.load(SeqCst)).collect();
    advance(&mut after, &pieces, &done)
}

/// The byte ranges to copy for written `pages` (64 KiB page numbers, each
/// with its written 4 KiB parts in `parts`, a bit each), joined where they
/// follow one another and cut to `[from, to)`.
fn copy_runs(pages: &[usize], parts: &[u16], from: usize, to: usize) -> Vec<(usize, usize)> {
    let page = crate::watch::PAGE;
    let part = page / 16;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (&p, &mask) in pages.iter().zip(parts) {
        for k in (0..16).filter(|k| mask >> k & 1 != 0) {
            let at = p * page + k * part;
            match runs.last_mut() {
                Some((_, e)) if *e == at => *e = at + part,
                _ => runs.push((at, at + part)),
            }
        }
    }
    runs.into_iter()
        .map(|(a, b)| (a.max(from), b.min(to)))
        .filter(|(a, b)| b > a)
        .collect()
}

/// Copies up what the CPU wrote in `[from, to)` of the twin since asking
/// `since`; the asking it stands under now (`None`: the kernel could not
/// answer).
fn sync_run(t: &Twin, from: usize, to: usize, since: u64) -> Option<u64> {
    let asking = std::time::Instant::now();
    let Some((now, pages)) = crate::watch::writes_after(from, to, false, since) else {
        STATS[3].fetch_add(1, Relaxed);
        return None;
    };
    // Of each page, the 4 KiB parts written since (the kernel's unit).
    let parts = crate::watch::parts_written(&pages.iter().map(|&(p, _)| (p, since)).collect::<Vec<_>>());
    STATS[4].fetch_add(asking.elapsed().as_micros() as u64, Relaxed);
    let pages: Vec<usize> = pages.iter().map(|&(p, _)| p).collect();
    let mut copied = 0u64;
    for (a, b) in copy_runs(&pages, &parts, from, to) {
        // SAFETY: the title's committed private memory and the twin, mapped,
        // at the same offset; `[a, b)` lies in `[t.start, t.end)`.
        unsafe { std::ptr::copy_nonoverlapping(a as *const u8, (t.mapped + (a - t.start)) as *mut u8, b - a) };
        copied += ((b - a) / 4096) as u64;
    }
    STATS[1].fetch_add(copied, Relaxed);
    Some(now)
}

/// A step of ours copied `len` bytes into title memory at `at`: the same
/// bytes go into the twin now, if it has them.
pub(crate) fn wrote_through(at: usize, len: usize) {
    let Some(t) = of(at as u64, len as u64) else { return };
    // SAFETY: the title's memory just written and the twin at the same offset.
    unsafe { std::ptr::copy_nonoverlapping(at as *const u8, (t.mapped + (at - t.start)) as *mut u8, len) };
}

/// For the frame-rate line.
pub(crate) fn log(frames: f64) {
    if !active() {
        return;
    }
    let s = STATS.each_ref().map(|s| s.swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "the twin of the title's graphics heap (VICTORY_HEAP_TWIN=1), per frame: {:.1} syncs ({:.1} left out, covered), {:.0} parts of 4 KiB copied ({:.1} MB), {:.2} ms ({:.2} asking the write watch); {:.1} askings the kernel could not answer; {:.1} found covered once waited for; ahead: {:.1} syncs, {:.2} ms",
        s[0],
        s[5],
        s[1],
        s[1] * 4096.0 / (1 << 20) as f64,
        s[2] / 1000.0,
        s[4] / 1000.0,
        s[3],
        s[7],
        s[8],
        s[9] / 1000.0,
    );
}

/// A buffer over `size` bytes of `heap` from `offset`, which shaders may
/// read and write.
fn place_plain(device: &ID3D12Device, heap: &ID3D12Heap, offset: u64, size: u64) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut placed: Option<ID3D12Resource> = None;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(heap, offset, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut placed)? };
    placed.ok_or_else(windows::core::Error::empty)
}

/// A buffer over title memory `[at, end)` (64 KiB aligned) in the twin, for
/// the title memory from `start` (`crate::port::place_in`): the card reads
/// and writes the twin there.
pub(crate) fn place(device: &ID3D12Device, at: u64, end: u64, start: u64) -> windows::core::Result<crate::inplace::Placed> {
    let t = of(at, end - at).ok_or_else(windows::core::Error::empty)?;
    // (The card reads it from now on: its twin is kept up to date there.)
    note_used(at, end - at);
    let buffer = place_plain(device, &t.heap, at - t.start as u64, end - at)?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(crate::inplace::Placed { buffer, heap: t.heap.clone(), gpu, bias: start - at })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_unless_asked_and_known() {
        // Nothing is made in a test: the twin is not there, and every hot
        // path's look says so.
        assert!(!active());
        assert!(!contains(0x1000_0000, 0x100));
        assert_eq!(start_of(0x1000_0000), None);
        assert_eq!(stamp(), 0);
        assert_eq!(needed(&[]), 0);
    }

    #[test]
    fn ranges_inside() {
        assert!(inside(0x1000, 0x3000, 0x1000, 0x2000));
        assert!(inside(0x1000, 0x3000, 0x2fff, 1));
        assert!(!inside(0x1000, 0x3000, 0x2fff, 2));
        assert!(!inside(0x1000, 0x3000, 0xfff, 1));
        // An end of 0: no twin.
        assert!(!inside(0, 0, 0, 0));
        // No wrap past the top.
        assert!(!inside(0x1000, u64::MAX, u64::MAX - 1, 4));
    }

    #[test]
    fn chunks_of_a_range() {
        let start = 0x1000_0000;
        assert_eq!(chunk_span(start, 8, start, 0), (0, 0));
        assert_eq!(chunk_span(start, 8, start, CHUNK), (0, 0));
        assert_eq!(chunk_span(start, 8, start, CHUNK + 1), (0, 1));
        assert_eq!(chunk_span(start, 8, start + CHUNK - 1, 2), (0, 1));
        // Cut to the last chunk (a twin whose end is not a whole chunk).
        assert_eq!(chunk_span(start, 2, start + CHUNK, 4 * CHUNK), (1, 1));
    }

    #[test]
    fn runs_of_used_chunks() {
        let used = [false, true, true, true, false, true, false, false, true, true];
        let at = |c: usize| used[c];
        assert_eq!(pieces(used.len(), at, None), vec![(1, 4), (5, 6), (8, 10)]);
        assert_eq!(pieces(used.len(), at, Some(2)), vec![(1, 3), (3, 4), (5, 6), (8, 10)]);
        assert!(pieces(4, |_| false, None).is_empty());
        assert_eq!(pieces(3, |_| true, Some(1)), vec![(0, 1), (1, 2), (2, 3)]);
    }

    #[test]
    fn askings_advance_only_where_answered() {
        let mut after = vec![3; 6];
        assert!(!advance(&mut after, &[(0, 2), (3, 5)], &[9, 0]));
        assert_eq!(after, vec![9, 9, 3, 3, 3, 3]);
        assert!(advance(&mut after, &[(2, 6)], &[11]));
        assert_eq!(after, vec![9, 9, 11, 11, 11, 11]);
    }

    #[test]
    fn written_parts_become_joined_copies() {
        let page = crate::watch::PAGE;
        let part = page / 16;
        // Page 2: parts 0, 1 and 15; page 3: part 0 (follows page 2's last).
        let runs = copy_runs(&[2, 3], &[0b1000_0000_0000_0011, 1], 0, usize::MAX);
        assert_eq!(runs, vec![(2 * page, 2 * page + 2 * part), (2 * page + 15 * part, 3 * page + part)]);
        // Cut to the asked range, and an empty cut left out.
        let runs = copy_runs(&[2], &[u16::MAX], 2 * page + part / 2, 2 * page + part);
        assert_eq!(runs, vec![(2 * page + part / 2, 2 * page + part)]);
        assert!(copy_runs(&[2], &[1], 3 * page, 4 * page).is_empty());
        assert!(copy_runs(&[2], &[0], 0, usize::MAX).is_empty());
    }

    #[test]
    fn a_sync_is_left_out_only_when_covered() {
        assert!(covered(false, 5, 5));
        assert!(covered(false, 5, 7));
        assert!(!covered(false, 5, 4));
        // A step of ours wrote: made.
        assert!(!covered(true, 5, 9));
        // Stamp unknown: made.
        assert!(!covered(false, 0, 9));
    }
}
