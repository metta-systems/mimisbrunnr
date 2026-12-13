//! Naming a device on the host (SPECIFICATION-DESIGN Appendix A): a path, a partition of it by
//! its GPT or MBR table (`#<n>`), or a byte range of it (`@<offset>[+<length>]`). The pool
//! records none of these; it knows its devices by the UUIDs in their superblocks.

use std::{
    fmt,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    str::FromStr,
};

use mimisbrunnr_storage::FileBlockDevice;

use crate::error::PoolError;

/// Which part of the file at a path the device is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicePart {
    Whole,
    /// Partition `n` (from 1) of the file's GPT, or MBR when it has no GPT.
    Partition(u32),
    /// `length` bytes from `offset`, or to the end of the file when `None`.
    Range { offset: u64, length: Option<u64> },
}

/// One device of a pool as the host names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSpec {
    pub path: PathBuf,
    pub part: DevicePart,
}

/// A size: digits, then optionally `K`, `M` or `G` (binary), either case.
fn parse_size(text: &str) -> Option<u64> {
    let (digits, unit) = match text.char_indices().last()? {
        (at, 'k' | 'K') => (&text[..at], 1 << 10),
        (at, 'm' | 'M') => (&text[..at], 1 << 20),
        (at, 'g' | 'G') => (&text[..at], 1 << 30),
        _ => (text, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

impl FromStr for DeviceSpec {
    type Err = PoolError;

    fn from_str(spec: &str) -> Result<Self, PoolError> {
        let invalid = |reason: &str| PoolError::InvalidDeviceSpec { spec: spec.to_string(), reason: reason.to_string() };
        let (path, part) = if let Some((path, number)) = spec.rsplit_once('#') {
            let number: u32 = number.parse().ok().filter(|number| *number > 0).ok_or_else(|| invalid("a partition is a number from 1"))?;
            (path, DevicePart::Partition(number))
        } else if let Some((path, range)) = spec.rsplit_once('@') {
            let (offset, length) = match range.split_once('+') {
                Some((offset, length)) => (offset, Some(parse_size(length).filter(|length| *length > 0).ok_or_else(|| invalid("bad length"))?)),
                None => (range, None),
            };
            (path, DevicePart::Range { offset: parse_size(offset).ok_or_else(|| invalid("bad offset"))?, length })
        } else {
            (spec, DevicePart::Whole)
        };
        if path.is_empty() {
            return Err(invalid("empty path"));
        }
        Ok(Self { path: PathBuf::from(path), part })
    }
}

impl fmt::Display for DeviceSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())?;
        match &self.part {
            DevicePart::Whole => Ok(()),
            DevicePart::Partition(number) => write!(f, "#{number}"),
            DevicePart::Range { offset, length: None } => write!(f, "@{offset}"),
            DevicePart::Range { offset, length: Some(length) } => write!(f, "@{offset}+{length}"),
        }
    }
}

impl DeviceSpec {
    /// The whole file at `path`.
    pub fn whole(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), part: DevicePart::Whole }
    }

    /// Open the device. A whole file is created or grown to `create_capacity` when given; a
    /// partition or range must already lie within its file.
    pub fn open(&self, create_capacity: Option<u64>, read_only: bool) -> Result<FileBlockDevice, PoolError> {
        Ok(match (&self.part, create_capacity) {
            (DevicePart::Whole, Some(capacity)) => FileBlockDevice::open(&self.path, capacity)?,
            (DevicePart::Whole, None) if read_only => FileBlockDevice::open_read_only(&self.path)?,
            (DevicePart::Whole, None) => FileBlockDevice::open_range(&self.path, 0, None, false)?,
            (DevicePart::Range { offset, length }, _) => FileBlockDevice::open_range(&self.path, *offset, *length, read_only)?,
            (DevicePart::Partition(number), _) => {
                let (offset, length) = partition_extent(&self.path, *number)?;
                FileBlockDevice::open_range(&self.path, offset, Some(length), read_only)?
            }
        })
    }

    /// Whether the file the device lives in exists.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }
}

/// Bytes of a partition-table sector.
const SECTOR: u64 = 512;
/// MBR partition type of a GPT's protective entry.
const MBR_TYPE_GPT_PROTECTIVE: u8 = 0xEE;

/// Byte offset and length of partition `number` (from 1) of the disk image at `path`: from
/// its GPT when its MBR is protective, else from its MBR's primary entries.
pub fn partition_extent(path: &Path, number: u32) -> Result<(u64, u64), PoolError> {
    let missing = |reason: String| PoolError::NoSuchPartition { path: path.to_path_buf(), number, reason };
    let mut file = File::open(path)?;
    let mut read = |offset: u64, length: usize| -> Result<Vec<u8>, PoolError> {
        let mut bytes = vec![0u8; length];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    };
    let u32_at = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
    let u64_at = |bytes: &[u8], at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"));
    let mbr = read(0, SECTOR as usize)?;
    if mbr[510..512] != [0x55, 0xAA] {
        return Err(missing("no partition table".into()));
    }
    let entry = |index: usize| &mbr[446 + index * 16..446 + (index + 1) * 16];
    if (0..4).any(|index| entry(index)[4] == MBR_TYPE_GPT_PROTECTIVE) {
        let header = read(SECTOR, SECTOR as usize)?;
        if &header[0..8] != b"EFI PART" {
            return Err(missing("protective MBR without a GPT header".into()));
        }
        let entries_lba = u64_at(&header, 72);
        let entry_count = u32_at(&header, 80);
        let entry_size = u64::from(u32_at(&header, 84));
        if number > entry_count || entry_size < 128 {
            return Err(missing(format!("the GPT has {entry_count} entries")));
        }
        let gpt_entry = read(entries_lba * SECTOR + u64::from(number - 1) * entry_size, 128)?;
        if gpt_entry[0..16].iter().all(|&byte| byte == 0) {
            return Err(missing("the GPT entry is unused".into()));
        }
        let (first, last) = (u64_at(&gpt_entry, 32), u64_at(&gpt_entry, 40));
        return Ok((first * SECTOR, (last + 1 - first) * SECTOR));
    }
    if number > 4 {
        return Err(missing("an MBR has four primary partitions".into()));
    }
    let primary = entry(number as usize - 1);
    let (first, sectors) = (u64::from(u32_at(primary, 8)), u64::from(u32_at(primary, 12)));
    if primary[4] == 0 || sectors == 0 {
        return Err(missing("the MBR entry is unused".into()));
    }
    Ok((first * SECTOR, sectors * SECTOR))
}

#[cfg(test)]
pub(crate) mod tests {
    use {super::*, std::io::Write};

    /// Write an image of `sectors` 512-byte sectors with a GPT whose entries are the
    /// `(first_lba, last_lba)` pairs given.
    pub(crate) fn gpt_image(path: &Path, sectors: u64, partitions: &[(u64, u64)]) {
        let mut image = vec![0u8; (sectors * SECTOR) as usize];
        image[446 + 4] = MBR_TYPE_GPT_PROTECTIVE;
        image[510..512].copy_from_slice(&[0x55, 0xAA]);
        let header = &mut image[512..1024];
        header[0..8].copy_from_slice(b"EFI PART");
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        for (index, (first, last)) in partitions.iter().enumerate() {
            let entry = &mut image[1024 + index * 128..1024 + (index + 1) * 128];
            entry[0..16].copy_from_slice(&[0xAF; 16]);
            entry[32..40].copy_from_slice(&first.to_le_bytes());
            entry[40..48].copy_from_slice(&last.to_le_bytes());
        }
        File::create(path).unwrap().write_all(&image).unwrap();
    }

    #[test]
    fn specs_parse_and_print() {
        let spec: DeviceSpec = "pool-demo/ssd.img".parse().unwrap();
        assert_eq!(spec, DeviceSpec::whole("pool-demo/ssd.img"));
        let spec: DeviceSpec = "/dev/sdb#2".parse().unwrap();
        assert_eq!(spec.part, DevicePart::Partition(2));
        let spec: DeviceSpec = "disk.img@1M+512M".parse().unwrap();
        assert_eq!(spec.part, DevicePart::Range { offset: 1 << 20, length: Some(512 << 20) });
        assert_eq!(spec.to_string(), format!("disk.img@{}+{}", 1 << 20, 512 << 20));
        assert_eq!("disk.img@4K".parse::<DeviceSpec>().unwrap().part, DevicePart::Range { offset: 4096, length: None });
        for bad in ["x#0", "x#two", "@1M", "x@1Q", "x@1M+0"] {
            assert!(bad.parse::<DeviceSpec>().is_err(), "{bad}");
        }
    }

    #[test]
    fn partitions_come_from_the_gpt_or_the_mbr() {
        let dir = tempfile::TempDir::new().unwrap();
        let gpt = dir.path().join("gpt.img");
        gpt_image(&gpt, 4096, &[(34, 2047), (2048, 4061)]);
        assert_eq!(partition_extent(&gpt, 2).unwrap(), (2048 * 512, 2014 * 512));
        assert!(matches!(partition_extent(&gpt, 3), Err(PoolError::NoSuchPartition { .. })));

        let mbr = dir.path().join("mbr.img");
        let mut image = vec![0u8; 8 * 512];
        image[510..512].copy_from_slice(&[0x55, 0xAA]);
        image[446 + 16 + 4] = 0x83;
        image[446 + 16 + 8..446 + 16 + 12].copy_from_slice(&4u32.to_le_bytes());
        image[446 + 16 + 12..446 + 16 + 16].copy_from_slice(&3u32.to_le_bytes());
        File::create(&mbr).unwrap().write_all(&image).unwrap();
        assert_eq!(partition_extent(&mbr, 2).unwrap(), (4 * 512, 3 * 512));
        assert!(partition_extent(&mbr, 1).is_err(), "unused entry");
    }
}
