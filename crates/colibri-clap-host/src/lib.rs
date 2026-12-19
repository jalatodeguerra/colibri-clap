//! The Rust layer of a Colibri CLAP plugin (real-time design 9.3).
//!
//! Work in progress: this crate will hold the CLAP entry on clack, the one main-thread `Vm` per
//! plugin instance, the activate sequence (design 9.2) and the audio processor that fills the
//! [`IoBlock`] and calls the compiled `@realtime` code. For now it only pins the block layout it
//! is written against.

pub use colibri_rt_abi::{IOBLOCK_ABI, IoBlock};

/// The `IoBlock` layout this crate is written against. A Colibri update that changes the layout
/// fails the test below, so the Rust layer is reviewed before it runs a block of the new shape.
pub const EXPECTED_IOBLOCK_ABI: u32 = 7;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_colibri_has_the_block_layout_this_crate_expects() {
        assert_eq!(IOBLOCK_ABI, EXPECTED_IOBLOCK_ABI);
        let io = IoBlock::empty();
        assert_eq!(io.abi, IOBLOCK_ABI);
        assert_eq!(io.size as usize, core::mem::size_of::<IoBlock>());
    }
}
