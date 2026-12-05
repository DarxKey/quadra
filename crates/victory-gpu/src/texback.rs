//! Textures shaders write that the title's own code then reads on the CPU.
//! On the console the CPU and the GPU share memory, so what a compute pass
//! stores into a texture is in title memory for the CPU to read. Here it stays
//! in the texture's host copy. The title's ocean is one: its wave passes write
//! a 256x256 height map (R32_FLOAT) and a displacement map (R32G32_FLOAT), and
//! its CPU code samples both, which is what boats float on; it read memory
//! nothing had written (run rw1, `VICTORY_READ_WATCH=1`: about 30 places in
//! the title read those two kinds), and boats sank.
//!
//! For textures of the kinds in `VICTORY_TEXTURE_BACK` (comma-separated
//! `<width>x<height>f<format>`, `f*` for any format; unset or `1`: the four
//! water formats found by the upstream trace and the phone's photograph;
//! `0`: none), a list in which
//! shaders write one through unordered access (for a kind with `+` before it,
//! also one that draws into it, copies or resolves into it) copies it
//! into a read-back buffer of ours when it closes, and once the list has run
//! the texels are tiled into the texture's title memory in the console's
//! layout, as the console's GPU would have left them.
//!
//! shortcut: by kind, not by texture: textures of those kinds the title never
//! reads are copied back too (about a megabyte per such list). The copy shows
//! what the list's last write left; a title read in between sees the frame
//! before, as it would before the console's GPU has run.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::object::This;

/// In a kind's place for the format: any.
const ANY: u32 = u32::MAX;

/// A kind copied back: width, height, format, and whether however written
/// (not only by shaders through unordered access).
type Kind = (u64, u32, u32, bool);

/// Whether `kind`, written by a shader's unordered access (`shader`) or
/// otherwise, is one of `kinds`.
fn among(kinds: &[Kind], kind: (u64, u32, u32), shader: bool) -> bool {
    kinds.iter().any(|&(w, h, f, however)| (w, h) == (kind.0, kind.1) && (f == ANY || f == kind.2) && (shader || however))
}

/// `VICTORY_BACK_TELL=1`: the kinds of textures the card writes or the title
/// copies into a buffer, and how, each time their count doubles. A texture
/// the title reads on the CPU that is not copied back shows as a kind written
/// rarely (the phone's photographs were saved black: found with this).
pub(crate) fn told(how: &'static str, resource: This) {
    static TELL: OnceLock<bool> = OnceLock::new();
    if !*TELL.get_or_init(|| std::env::var_os("VICTORY_BACK_TELL").is_some_and(|v| v != "0")) {
        return;
    }
    let Some((width, height, format)) = crate::resource::texture_kind(resource) else { return };
    static SEEN: Mutex<Option<std::collections::HashMap<(&'static str, u64, u32, u32), u64>>> = Mutex::new(None);
    let times = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let n = seen.get_or_insert_with(Default::default).entry((how, width, height, format)).or_insert(0);
        *n += 1;
        *n
    };
    if times.is_power_of_two() {
        tracing::info!(how, width, height, format, times, "a kind of texture written on the card (VICTORY_BACK_TELL=1)");
    }
}

/// The kinds copied back.
fn kinds() -> &'static [Kind] {
    static KINDS: OnceLock<Vec<Kind>> = OnceLock::new();
    KINDS.get_or_init(|| {
        // The last one is the phone's photograph: an R8G8B8A8 target the title
        // draws once per shot and encodes as a JPEG on the CPU (it saved
        // black pictures; run of 4 December with VICTORY_BACK_TELL=1).
        const DEFAULT: &str = "256x256f41,256x256f16,64x64f16,128x128f36,+960x536f28";
        let list = match std::env::var("VICTORY_TEXTURE_BACK").as_deref() {
            Ok("1") | Err(_) => DEFAULT.to_owned(),
            Ok(spec) => spec.to_owned(),
        };
        let kinds: Vec<Kind> = list
            .split(',')
            .filter_map(|k| {
                let k = k.trim();
                let however = k.starts_with('+');
                let (size, format) = k.trim_start_matches('+').split_once('f')?;
                let (w, h) = size.split_once('x')?;
                let format = if format == "*" { ANY } else { format.parse().ok()? };
                Some((w.parse().ok()?, h.parse().ok()?, format, however))
            })
            .collect();
        if !kinds.is_empty() {
            tracing::info!(?kinds, "textures of these kinds that shaders write are copied back into title memory (VICTORY_TEXTURE_BACK)");
        }
        kinds
    })
}

/// Whether title texture `resource`, written by a shader's unordered access
/// (`shader`) or otherwise, is of a kind copied back.
pub(crate) fn wanted(resource: This, shader: bool) -> bool {
    let kinds = kinds();
    !kinds.is_empty()
        && crate::resource::texture_kind(resource).is_some_and(|k| among(kinds, k, shader))
}

/// An outstanding write to a specific allocation. Mapping and resource
/// changes invalidate only the writes that could touch the replaced memory.
struct Ticket {
    owner: usize,
    at: usize,
    end: usize,
    valid: AtomicBool,
}

static TICKETS: Mutex<Vec<Weak<Ticket>>> = Mutex::new(Vec::new());
static TRACKING: AtomicBool = AtomicBool::new(false);

fn track(owner: usize, at: usize, end: usize) -> Arc<Ticket> {
    let ticket = Arc::new(Ticket { owner, at, end, valid: AtomicBool::new(true) });
    let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|weak| weak.strong_count() != 0);
    tickets.push(Arc::downgrade(&ticket));
    TRACKING.store(true, Ordering::Relaxed);
    ticket
}

fn invalidate(matches: impl Fn(&Ticket) -> bool) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    TICKETS.lock().unwrap_or_else(|e| e.into_inner()).retain(|weak| {
        let Some(ticket) = weak.upgrade() else { return false };
        if matches(&ticket) {
            ticket.valid.store(false, Ordering::Release);
        }
        true
    });
}

pub(crate) fn released(owner: usize) {
    invalidate(|ticket| ticket.owner == owner);
}

pub(crate) fn replaced(at: usize) {
    invalidate(|ticket| ticket.at == at);
}

pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    invalidate(|ticket| at < ticket.end && ticket.at < end);
}

pub(crate) struct Target {
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Target {
    pub(crate) fn new(resource: This) -> Option<Self> {
        // Keep the host copy independently of the title's resource lifetime.
        let copy = crate::resource::host_copy(resource)?;
        let _mapping = crate::watch::title_memory_reading();
        let (layout, at, size) = crate::resource::title_texture(resource)?;
        let end = at.checked_add(size).filter(|&end| at != 0 && end > at)?;
        let ticket = track(resource as usize, at, end);
        Some(Self { copy, layout, ticket })
    }

    pub(crate) fn owner(&self) -> usize { self.ticket.owner }
}

/// The readback resources and the allocation the pixels belong to.
pub(crate) struct Back {
    buffer: ID3D12Resource,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    mips: u32,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

/// Read-back buffers whose pixels have landed, by their size, for the next
/// texture of that size (`VICTORY_BACK_POOL=1`; off: each makes its own).
/// Off since series DX214-217: the translating threads' time fell 3.5%, but
/// the frame was 1.5 ms longer in both pairs, with twice the submissions
/// refused for the card's steps.
///
/// Why: every texture copied back made a committed buffer of its own, a call
/// into the kernel at each, some twenty a frame from the threads that
/// translate lists: 3.7% of their time (profile DX207). The title copies back
/// the same few textures every frame, so the sizes are a handful.
struct Pool(Mutex<std::collections::BTreeMap<u64, Vec<ID3D12Resource>>>);

// SAFETY: buffers (free-threaded) nobody uses, behind a lock.
unsafe impl Send for Pool {}
// SAFETY: as above.
unsafe impl Sync for Pool {}

static POOL: Pool = Pool(Mutex::new(std::collections::BTreeMap::new()));

/// Kept of a size at most.
const POOLED: usize = 32;

fn pooled() -> bool {
    crate::asked_for!("VICTORY_BACK_POOL")
}

/// A read-back buffer of `size` bytes: one kept, else a new one.
fn buffer_of(host: &crate::host::Host, size: u64) -> Option<ID3D12Resource> {
    if pooled()
        && let Some(buffer) = POOL.0.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&size).and_then(Vec::pop)
    {
        return Some(buffer);
    }
    host.read_back_buffer(size)
}

impl Drop for Back {
    /// The list that wrote the buffer has run or never will (its deferred
    /// work is let go only then): the buffer is free for another.
    fn drop(&mut self) {
        if !pooled() {
            return;
        }
        // SAFETY: a live buffer of ours.
        let size = unsafe { self.buffer.GetDesc() }.Width;
        let mut pool = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
        let kept = pool.entry(size).or_default();
        if kept.len() < POOLED {
            kept.push(self.buffer.clone());
        }
    }
}

impl Back {
    pub(crate) fn range(&self) -> (usize, usize) {
        (self.ticket.at, self.ticket.end)
    }
}

/// Records a host copy from a texture already in COPY_SOURCE.
pub(crate) fn record(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    if !target.ticket.valid.load(Ordering::Acquire) {
        return None;
    }
    let host = crate::host::host()?;
    let texture = &target.copy.texture;
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { texture.GetDesc() };
    let mips = u32::from(desc.MipLevels.max(1));
    let subresources = mips * u32::from(desc.DepthOrArraySize.max(1));
    let n = subresources as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: out arrays of `n` entries.
    unsafe {
        host.device.GetCopyableFootprints(
            &desc,
            0,
            subresources,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        )
    };
    // The last footprint's advertised extent can omit row-end padding.
    // The tiler reads a pitched slice, so the mapped buffer must include it.
    for (footprint, &rows) in footprints.iter().zip(&rows) {
        let format = footprint.Footprint;
        let pitched = u64::from(format.RowPitch)
            .checked_mul(u64::from(rows))?
            .checked_mul(u64::from(format.Depth))?;
        total = total.max(footprint.Offset.checked_add(pitched)?);
    }
    let buffer = buffer_of(host, total.max(1))?;
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        // SAFETY: an open list; the texture is in the copy-source state.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    Some(Back { buffer, footprints, rows, mips, layout: target.layout, ticket: target.ticket })
}

/// Once the list has run, tile its texels back into the same title allocation.
pub(crate) fn land(back: &Back) {
    static COPIED: AtomicU64 = AtomicU64::new(0);
    static STALE: AtomicU64 = AtomicU64::new(0);
    let _mapping = crate::watch::title_memory_reading();
    let _ticket_guard = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    if !back.ticket.valid.load(Ordering::Acquire) {
        let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
        if skipped.is_power_of_two() {
            tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
        }
        return;
    }
    let (at, end) = back.range();
    let size = end - at;
    let mut tiled = vec![0u8; size];
    // Keep title bytes the subresources do not cover.
    if !crate::host::read_into(at as *const u8, &mut tiled) {
        return;
    }
    let mut data = std::ptr::null_mut();
    // SAFETY: our read-back buffer, written by the list that has run.
    unsafe {
        if back.buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
            return;
        }
    }
    for (i, (footprint, &rows)) in back.footprints.iter().zip(&back.rows).enumerate() {
        let (mip, slice) = (i as u32 % back.mips, i as u32 / back.mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * rows as usize * f.Depth as usize;
        // SAFETY: the subresource's part of the mapped buffer.
        let linear = unsafe { std::slice::from_raw_parts(data.cast::<u8>().add(footprint.Offset as usize), len) };
        if let Err(e) = back.layout.tile(&mut tiled, mip, slice, linear, pitch, pitch * rows as usize) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(?e, mip, slice, "a texture copied back could not be tiled"));
            // SAFETY: mapped above.
            unsafe { back.buffer.Unmap(0, None) };
            return;
        }
    }
    // SAFETY: mapped above.
    unsafe { back.buffer.Unmap(0, None) };
    crate::host::copy_mapped(at as *mut u8, tiled.as_ptr(), size, true);
    let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if copied == 1 || copied.is_multiple_of(128) {
        tracing::info!(copied, bytes = size, "texture readback landed");
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_with_any_format_takes_every_format_of_its_size() {
        let kinds = [(256, 256, 41, false), (960, 536, ANY, true)];
        assert!(among(&kinds, (256, 256, 41), true));
        assert!(!among(&kinds, (256, 256, 28), true));
        assert!(among(&kinds, (960, 536, 28), true));
        assert!(among(&kinds, (960, 536, 87), false));
        assert!(!among(&kinds, (536, 960, 28), true));
        // A kind without `+` is copied back only when shaders wrote it.
        assert!(!among(&kinds, (256, 256, 41), false));
    }

    #[test]
    fn only_readbacks_for_changed_allocations_are_invalidated() {
        let first = track(91, 0x1000, 0x2000);
        let next = track(92, 0x2000, 0x3000);
        let far = track(93, 0x4000, 0x5000);

        remapped(0x0f00, 0x200);
        assert!(!first.valid.load(Ordering::Acquire));
        assert!(next.valid.load(Ordering::Acquire));
        replaced(0x2000);
        assert!(!next.valid.load(Ordering::Acquire));
        assert!(far.valid.load(Ordering::Acquire));

        released(93);
        assert!(!far.valid.load(Ordering::Acquire));
        assert!(track(94, 0x2000, 0x3000).valid.load(Ordering::Acquire));
    }
}
