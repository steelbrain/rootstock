//! Units that are made from several pages, as they lie in the file: which pages these are, and the unit.

use alloc::sync::Arc;
use alloc::vec::Vec;

use image::Image;
use image::reader::{Reader, Short};

use super::PageDigest;

/// How many pages it may have words of.
pub(super) const REGION_PAGES: usize = 8;

/// A unit of several pages. Of each page it says how many bytes it is from the first one, which is where the unit is entered, and what
/// is in it.
pub type Region = (Arc<[(i64, PageDigest)]>, Image);

/// The word of the first page that it is entered at.
pub(super) fn entry((_, unit): &Region) -> Option<u32> {
    unit.entries().next()
}

/// Whether both are for the same entry.
pub(super) fn is_for(region: &Region, other: &Region) -> bool {
    region.0.first() == other.0.first() && entry(region) == entry(other)
}

/// The bytes that it has in the file.
pub(super) fn len((pages, unit): &Region) -> usize {
    8 + 16 * pages.len() + unit.bytes().len()
}

pub(super) fn write((pages, unit): &Region, bytes: &mut Vec<u8>) {
    bytes.extend((pages.len() as u64).to_le_bytes());
    for (distance, page) in &**pages {
        bytes.extend(distance.to_le_bytes());
        bytes.extend(page.0.to_le_bytes());
    }
    bytes.extend(unit.bytes());
}

/// `None`: it is damaged.
pub(super) fn read(record: &Arc<Vec<u8>>) -> Option<Region> {
    let mut rest = Reader(record);
    let read = |rest: &mut Reader<'_>| -> Result<Arc<[(i64, PageDigest)]>, Short> {
        let count = u64::from_le_bytes(rest.array()?);
        if !(1..=REGION_PAGES as u64).contains(&count) {
            return Err(Short);
        }
        let page = |_| {
            let distance = i64::from_le_bytes(rest.array()?);
            Ok((distance, PageDigest(u64::from_le_bytes(rest.array()?))))
        };
        (0..count).map(page).collect()
    };
    let pages = read(&mut rest).ok()?;
    let unit = Image::all_of(record, record.len() - rest.0.len()).next()?;
    Some((pages, unit)).filter(|region| entry(region).is_some())
}

#[cfg(test)]
mod tests {
    use super::super::tests::full;
    use super::*;

    #[test]
    fn a_damaged_one_is_none() {
        let unit = Image::new(&full(4), &[7; 1024]).unwrap();
        let mut bytes = Vec::new();
        write(
            &([(0, PageDigest(1)); REGION_PAGES].into(), unit),
            &mut bytes,
        );
        assert!(read(&Arc::new(bytes.clone())).is_some());
        for len in 0..bytes.len() {
            assert!(read(&Arc::new(bytes[..len].to_vec())).is_none(), "{len}");
        }
        for count in [0, 7, 9, u8::MAX] {
            bytes[0] = count;
            assert!(read(&Arc::new(bytes.clone())).is_none(), "{count}");
        }
        bytes[7] = 1;
        assert!(read(&Arc::new(bytes)).is_none());
    }
}
