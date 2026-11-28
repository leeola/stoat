//! The paint that reads the state: the cell frame, what the app sends stoatty
//! each frame over the APC wire, and the pages of the smooth-scroll pools.
//!
//! It sits between `stoat_state` and `stoat`, so an edit to the paint
//! recompiles this crate and `stoat` and leaves the state alone.

pub mod apc_emit;
pub mod render;
pub mod smooth_scroll;
