//! Views of a texture in a format outside its family.
//!
//! The title packs light as R9G9B9E5 into R32_UINT textures with compute
//! shaders (which cannot write R9G9B9E5) and reads them through shader
//! views it places at the textures' addresses in R9G9B9E5. D3D12 views a
//! typed texture only in formats of its family, so such a view has had a
//! texture of its own, copied into from the written one whenever a list
//! reads it (`crate::resource::alias_of`, `crate::texture::alias`): some 80
//! copies through a buffer a frame, about 0.9 ms of the card's time.
//!
//! Where the host has relaxed format casting
//! (`RelaxedFormatCastingSupported`) and `ID3D12Device10`, a texture
//! shaders write in a format the pair table names is made castable to the
//! format it is read in (`crate::resource` `host_texture_as`), and a view
//! placed at its memory in that format is a view of it
//! (`crate::resource::cast_at`, `crate::descriptor::host::placed_texture`):
//! no texture of its own, no copy. Anything the rule does not take is left
//! to the copy, as before.
//!
//! `VICTORY_FORMAT_CAST=0`: never, the copies as before (read once: whether
//! a texture is castable is decided when it is made).
//!
//! The idea, the pair table and the counts come from the community fork
//! gamingwithhomie/larp (`crates/larp-gpu/src/formatviews.rs`, GPL-3.0),
//! adapted to this layer's legacy resource states.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The pairs (format written, format read through a placed view), as host
/// formats: the title has one (R32_UINT written, R9G9B9E5 read). A pair is
/// added only when a copy's line ("read from that texture by a copy on the
/// host", `crate::texture::alias`) names it.
const CASTS: [(u32, u32); 1] = [(42, 67)];

/// Whether the pair table casts textures written as `written` to `read`
/// (host formats).
pub(crate) fn pair(written: u32, read: u32) -> bool {
    CASTS.contains(&(written, read))
}

/// Whether `read` (a host format) is the read side of a pair: only a view
/// in such a format is looked up as a cast view.
pub(crate) fn read_side(read: u32) -> bool {
    CASTS.iter().any(|c| c.1 == read)
}

/// The formats outside its family a host texture of `format` (the host's),
/// with resource `flags` and `samples`, is to be made castable to: those
/// the pair table pairs with its format, for a texture shaders write
/// (unordered access) that is no depth texture and has one sample. Empty
/// for every other texture.
pub(crate) fn casts_for(format: u32, flags: u32, samples: u32) -> Vec<u32> {
    const DEPTH: u32 = 0x2;
    const UNORDERED: u32 = 0x4;
    if flags & UNORDERED == 0 || flags & DEPTH != 0 || samples > 1 {
        return Vec::new();
    }
    CASTS
        .iter()
        .filter(|c| c.0 == format)
        .map(|c| c.1)
        .collect()
}

/// Whether textures are made castable and placed views in their other
/// format made views of them: the switch, the host's relaxed format
/// casting and its `ID3D12Device10` (`CreateCommittedResource3`). Asked
/// once; the first ask says which, and why.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(&on) = ON.get() {
        return on;
    }
    // (Asked before the host exists: nothing is made yet, and the answer
    // waits for it.)
    let Some(host) = crate::host::host() else {
        return false;
    };
    *ON.get_or_init(|| {
        let switch = std::env::var_os("VICTORY_FORMAT_CAST").is_none_or(|v| v != "0");
        let (_, relaxed) = crate::resource::casting_support();
        let device10 = windows::core::Interface::cast::<
            windows::Win32::Graphics::Direct3D12::ID3D12Device10,
        >(&host.device)
        .is_ok();
        let on = switch && relaxed && device10;
        tracing::info!(
            on,
            switch,
            relaxed_format_casting = relaxed,
            device10,
            "format views: a texture shaders write as R32_UINT is made castable to R9G9B9E5 and the \
             views placed at its memory in R9G9B9E5 are views of it, with no copy \
             (VICTORY_FORMAT_CAST=0, or a host without relaxed casting or ID3D12Device10: copied \
             into a texture of their own, as before)"
        );
        on
    })
}

/// Whether views of a texture of several levels are views of it too
/// (`VICTORY_FORMAT_CAST_LEVELS=1`; off by default: they are copied, as
/// before). The title builds the screen probes' light atlas (2048x64, four
/// levels) with commands that read a level through such a view and write
/// another: a view of the texture itself is read in the unordered access
/// state the write needs, which D3D12 leaves undefined, and the textures
/// flickered in play (run 312: six such reads a frame, all of that atlas).
/// The copy reads a snapshot taken before the command, in the read state.
pub(crate) fn levels() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FORMAT_CAST_LEVELS").is_some_and(|v| v == "1"))
}

/// The barrier layout a texture made castable starts in
/// (`CreateCommittedResource3` takes a layout, not a state), for the legacy
/// state `state` the layer then tracks it in: the layout that state is
/// equivalent to. `None` for a state without one plain equivalent: such a
/// texture is made as before, not castable.
pub(crate) fn layout_for(state: u32) -> Option<i32> {
    use windows::Win32::Graphics::Direct3D12::*;
    let layout = match state {
        0 => D3D12_BARRIER_LAYOUT_COMMON,
        0x4 => D3D12_BARRIER_LAYOUT_RENDER_TARGET,
        0x8 => D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
        0xc0 => D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
        0x400 => D3D12_BARRIER_LAYOUT_COPY_DEST,
        0x800 => D3D12_BARRIER_LAYOUT_COPY_SOURCE,
        _ => return None,
    };
    Some(layout.0)
}

/// Counts, since the start unless said.
#[derive(Clone, Copy)]
pub(crate) enum N {
    /// Host textures made castable.
    Made,
    /// Host textures the rule takes, made as before: format views are off
    /// (the switch, or the host has no answer); the creation failed, or
    /// the texture starts in a state of no plain layout.
    Off,
    Failed,
    /// Slots made with a cast view: a view of the written texture.
    Views,
    /// Slots of views of a pair at a texture the host writes left to the
    /// copy: a shape the rule does not take; the texture's host copy is not
    /// castable.
    LeftShape,
    LeftNotCastable,
    /// ... a texture of several levels ([`levels`]).
    LeftLevels,
    /// Per frame: the copies `crate::texture::alias` recorded.
    Copies,
    /// Per frame: reads of a cast view that also copied into the texture
    /// made for that memory before the cast (a slot may still show it).
    AlsoCopied,
    /// Per frame: reads of a cast view by a command that also writes the
    /// texture (its state stays unordered access).
    Both,
    /// Per frame: textures a command read through a cast view and its
    /// views then moved to unordered access (read and written by it, the
    /// read in the write's state).
    ReadFirst,
}
const COUNTS: usize = 11;
static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

pub(crate) fn add(n: N, by: u64) {
    COUNT[n as usize].fetch_add(by, Relaxed);
}

/// The diagnostics report's line (with the copies' line, per `frames`).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    let at = |n: N| COUNT[n as usize].load(Relaxed);
    let per_frame = |n: N| COUNT[n as usize].swap(0, Relaxed) as f64 / frames.max(1.0);
    tracing::info!(
        "format views (VICTORY_FORMAT_CAST, on {}): castable host textures made {}; made not \
         castable: off {}, failed {}; slots made with a cast view {}; left to the copy: shape {}, \
         not castable {}, several levels {}; per frame: alias copies {:.1}, cast reads also copied {:.1}, cast reads \
         by a command writing the texture {:.1}, cast reads then written by the command {:.1}",
        on(),
        at(N::Made),
        at(N::Off),
        at(N::Failed),
        at(N::Views),
        at(N::LeftShape),
        at(N::LeftNotCastable),
        at(N::LeftLevels),
        per_frame(N::Copies),
        per_frame(N::AlsoCopied),
        per_frame(N::Both),
        per_frame(N::ReadFirst),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_side_of_a_pair_is_castable_to_the_read_side() {
        const UNORDERED: u32 = 0x4;
        assert!(pair(42, 67));
        assert!(read_side(67));
        assert!(!read_side(42));
        assert!(!pair(67, 42));
        assert!(!pair(42, 42));
        assert_eq!(casts_for(42, UNORDERED, 1), vec![67]);
        assert_eq!(casts_for(42, UNORDERED | 0x1, 0), vec![67]);
    }

    #[test]
    fn other_textures_are_not_castable() {
        const UNORDERED: u32 = 0x4;
        // No unordered access, depth, several samples, another format.
        assert!(casts_for(42, 0, 1).is_empty());
        assert!(casts_for(42, 0x1, 1).is_empty());
        assert!(casts_for(42, UNORDERED | 0x2, 1).is_empty());
        assert!(casts_for(42, UNORDERED, 4).is_empty());
        assert!(casts_for(41, UNORDERED, 1).is_empty());
        assert!(casts_for(67, UNORDERED, 1).is_empty());
    }

    #[test]
    fn layouts_of_plain_states() {
        assert_eq!(layout_for(0), Some(0));
        assert_eq!(layout_for(0x8), Some(3));
        assert_eq!(layout_for(0xc0), Some(6));
        assert_eq!(layout_for(0x40), None);
        assert_eq!(layout_for(0x8 | 0x400), None);
    }
}
