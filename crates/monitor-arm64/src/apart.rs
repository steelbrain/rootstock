//! Where the other monitor joins large pieces of the [heap](crate::heap) from single frames, this one has none: they fail if there is no block
//! for them.

/// The first page of a joined piece.
pub(crate) const fn page(_: u64) -> Option<u64> {
    None
}

pub(crate) const fn frame(page: u64) -> u64 {
    page
}

pub(crate) const fn take(_: u64) -> Option<*mut u8> {
    None
}

pub(crate) const fn give(_: u64, _: u64) {}

pub(crate) const fn is_first() -> bool {
    false
}
