//! ESP (EFI System Partition) inspection.
//!
//! The boot path TDVF actually walks on our disks is:
//!   TDVF → `/EFI/BOOT/BOOTX64.EFI` (systemd-boot fallback) → UKI in
//!   `/EFI/Linux/<entry>.efi`
//!
//! Each PE load is measured as a separate
//! `EV_EFI_BOOT_SERVICES_APPLICATION` event extended into RTMR[1]. The
//! UKI's Authenticode hash is easy to compute (we have the .efi as
//! `output/<name>/uki.efi`), but systemd-boot's bytes live inside the
//! disk's ESP — there's no separate "bootloader" file step in the confos
//! pipeline. This module pulls the bootloader bytes out of the disk
//! image at measurement time.
//!
//! On confos-built disks the first partition is the ESP, formatted FAT32,
//! and the fallback bootloader is at `/EFI/BOOT/BOOTX64.EFI` per the UEFI
//! removable-media boot policy (which is what TDVF chases since the
//! variable store is fresh and no Boot#### entry points elsewhere).

use std::io::Cursor;
use std::ops::Range;

use anyhow::{bail, Context, Result};

/// Path to the UEFI removable-media fallback bootloader inside the ESP.
/// Same path mkosi uses when it lays down systemd-boot.
pub const FALLBACK_BOOTLOADER_PATH: &str = "EFI/BOOT/BOOTX64.EFI";

// EFI System Partition GUID per the UEFI spec, little-endian on disk.
const ESP_GUID: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

const LBA_SIZE: usize = 512;

fn lba_offset(lba: u64) -> Option<usize> {
    usize::try_from(lba).ok()?.checked_mul(LBA_SIZE)
}

fn entry_range(entries_off: usize, index: usize, size: usize) -> Option<Range<usize>> {
    let off = index.checked_mul(size)?.checked_add(entries_off)?;
    Some(off..off.checked_add(size)?)
}

/// `None` once the entry lies past the disk's end.
fn partition_entry(
    disk: &[u8],
    entries_off: usize,
    index: usize,
    size: usize,
) -> Result<Option<&[u8]>> {
    let range =
        entry_range(entries_off, index, size).context("GPT partition entry offset overflows")?;
    Ok(disk.get(range))
}

fn esp_bytes(disk: &[u8], first_lba: u64, last_lba: u64) -> Result<&[u8]> {
    if first_lba > last_lba {
        bail!("GPT claims ESP starts at LBA {first_lba}, after its last LBA {last_lba}");
    }
    let start = lba_offset(first_lba).context("ESP first LBA is out of range")?;
    let end = last_lba
        .checked_add(1)
        .and_then(lba_offset)
        .context("ESP last LBA is out of range")?;
    if end > disk.len() {
        bail!(
            "GPT claims ESP runs to byte {} but disk image is only {} bytes",
            end,
            disk.len()
        );
    }
    disk.get(start..end)
        .context("ESP range lies outside the disk image")
}

/// Read a file out of the ESP partition embedded in a raw disk image.
///
/// Walks the GPT to find the first ESP-typed partition, opens its FAT32
/// volume read-only, and returns the file bytes verbatim. The disk image
/// must be a complete GPT-partitioned raw disk (sector 0 = protective
/// MBR, sector 1 = GPT header).
pub fn read_esp_file(disk: &[u8], path: &str) -> Result<Vec<u8>> {
    // GPT header lives at LBA 1 (offset 512). We re-parse it here rather
    // than reuse `rtmr::compute_gpt_event_hash`'s parser because that
    // one returns the measurement hash, not the partition table fields
    // we need to find the ESP boundaries.
    if disk.len() < 1024 {
        bail!("disk image too small for a GPT header");
    }
    let gpt_header = &disk[512..512 + 92];
    if &gpt_header[0..8] != b"EFI PART" {
        bail!("disk image does not start with a GPT (no `EFI PART` signature at LBA 1)");
    }
    let partition_entry_lba = u64::from_le_bytes(
        gpt_header[72..80]
            .try_into()
            .context("reading partition_entry_lba from GPT header")?,
    );
    let num_entries = u32::from_le_bytes(
        gpt_header[80..84]
            .try_into()
            .context("reading number_of_partition_entries from GPT header")?,
    );
    let entry_size = u32::from_le_bytes(
        gpt_header[84..88]
            .try_into()
            .context("reading size_of_partition_entry from GPT header")?,
    );
    if entry_size < 128 {
        bail!(
            "GPT partition entry size {} below the 128-byte minimum",
            entry_size
        );
    }

    let entries_off =
        lba_offset(partition_entry_lba).context("GPT partition entry LBA is out of range")?;
    let entry_size = entry_size as usize;
    let mut esp_first_lba: Option<u64> = None;
    let mut esp_last_lba: Option<u64> = None;
    for i in 0..(num_entries as usize) {
        let Some(entry) = partition_entry(disk, entries_off, i, entry_size)? else {
            break;
        };
        if entry[0..16] != ESP_GUID {
            continue;
        }
        esp_first_lba = Some(u64::from_le_bytes(
            entry[32..40]
                .try_into()
                .context("reading partition first_lba")?,
        ));
        esp_last_lba = Some(u64::from_le_bytes(
            entry[40..48]
                .try_into()
                .context("reading partition last_lba")?,
        ));
        break;
    }
    let (first_lba, last_lba) = match (esp_first_lba, esp_last_lba) {
        (Some(a), Some(b)) => (a, b),
        _ => bail!("no ESP partition found in the disk image's GPT"),
    };

    let esp_slice = esp_bytes(disk, first_lba, last_lba)?;

    // fatfs wants a Read + Write + Seek. Vec<u8> over the ESP slice gives
    // us all three; nothing here writes, but the trait bound requires it.
    let cursor = Cursor::new(esp_slice.to_vec());
    let fs = fatfs::FileSystem::new(cursor, fatfs::FsOptions::new())
        .context("opening FAT32 filesystem on ESP partition")?;
    let root = fs.root_dir();

    // Walk the path component-by-component. fatfs's open_file takes a
    // single relative segment per call, not a slash-delimited path.
    let mut cur_dir = root;
    let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let (file_name, dir_components) = components
        .split_last()
        .ok_or_else(|| anyhow::anyhow!("empty path"))?;
    for comp in dir_components {
        cur_dir = cur_dir
            .open_dir(comp)
            .with_context(|| format!("opening ESP directory {comp:?} while resolving {path:?}"))?;
    }
    let mut file = cur_dir
        .open_file(file_name)
        .with_context(|| format!("opening ESP file {path:?}"))?;

    use std::io::Read;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("reading ESP file {path:?}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use super::*;

    const HEADER: usize = 512;
    const ENTRIES: usize = 2 * 512;

    fn disk_with_esp(entries_lba: u64, first_lba: u64, last_lba: u64) -> Vec<u8> {
        let mut disk = vec![0; 64 * 512];
        disk[HEADER..HEADER + 8].copy_from_slice(b"EFI PART");
        disk[HEADER + 72..HEADER + 80].copy_from_slice(&entries_lba.to_le_bytes());
        disk[HEADER + 80..HEADER + 84].copy_from_slice(&1u32.to_le_bytes());
        disk[HEADER + 84..HEADER + 88].copy_from_slice(&128u32.to_le_bytes());
        write_esp_entry(&mut disk, 0, first_lba, last_lba);
        disk
    }

    fn write_esp_entry(disk: &mut [u8], index: usize, first_lba: u64, last_lba: u64) {
        let entry = ENTRIES + index * 128;
        disk[entry..entry + 16].copy_from_slice(&ESP_GUID);
        disk[entry + 32..entry + 40].copy_from_slice(&first_lba.to_le_bytes());
        disk[entry + 40..entry + 48].copy_from_slice(&last_lba.to_le_bytes());
    }

    fn read_error(entries_lba: u64, first_lba: u64, last_lba: u64) -> String {
        let disk = disk_with_esp(entries_lba, first_lba, last_lba);
        let error = read_esp_file(&disk, FALLBACK_BOOTLOADER_PATH).unwrap_err();
        format!("{error:#}")
    }

    fn fat_volume_with_bootloader(sectors: usize) -> Vec<u8> {
        let mut volume = Cursor::new(vec![0; sectors * 512]);
        fatfs::format_volume(&mut volume, fatfs::FormatVolumeOptions::new()).unwrap();
        {
            let fs = fatfs::FileSystem::new(&mut volume, fatfs::FsOptions::new()).unwrap();
            let efi = fs.root_dir().create_dir("EFI").unwrap();
            let mut file = efi
                .create_dir("BOOT")
                .unwrap()
                .create_file("BOOTX64.EFI")
                .unwrap();
            file.write_all(b"bootloader").unwrap();
        }
        volume.into_inner()
    }

    #[test]
    fn reads_the_file_from_an_esp_after_another_partition() {
        let volume = fat_volume_with_bootloader(2048);
        let mut disk = disk_with_esp(2, 0, 0);
        disk[ENTRIES..ENTRIES + 16].copy_from_slice(&[0x11; 16]);
        disk[HEADER + 80..HEADER + 84].copy_from_slice(&2u32.to_le_bytes());
        write_esp_entry(&mut disk, 1, 64, 64 + 2048 - 1);
        disk.extend_from_slice(&volume);
        assert_eq!(
            read_esp_file(&disk, FALLBACK_BOOTLOADER_PATH).unwrap(),
            b"bootloader"
        );
    }

    #[test]
    fn reaches_the_filesystem_for_a_range_inside_the_disk() {
        assert!(read_error(2, 34, 63).contains("opening FAT32 filesystem"));
    }

    #[test]
    fn refuses_an_esp_that_runs_past_the_disk() {
        assert!(read_error(2, 34, 64).contains("disk image is only"));
    }

    #[test]
    fn refuses_an_esp_that_starts_after_it_ends() {
        assert!(read_error(2, 40, 34).contains("after its last LBA"));
        assert!(read_error(2, 35, 34).contains("after its last LBA"));
    }

    #[test]
    fn refuses_a_last_lba_whose_successor_overflows() {
        assert!(read_error(2, 34, u64::MAX).contains("last LBA is out of range"));
    }

    #[test]
    fn refuses_a_first_lba_beyond_any_byte_offset() {
        assert!(read_error(2, 1 << 60, 1 << 60).contains("first LBA is out of range"));
    }

    #[test]
    fn refuses_a_last_lba_beyond_any_byte_offset() {
        assert!(read_error(2, 34, 1 << 60).contains("last LBA is out of range"));
    }

    #[test]
    fn refuses_a_partition_entry_that_wraps_the_address_space() {
        let mut disk = disk_with_esp((usize::MAX / 512) as u64, 34, 63);
        disk[HEADER + 84..HEADER + 88].copy_from_slice(&1024u32.to_le_bytes());
        let error = read_esp_file(&disk, FALLBACK_BOOTLOADER_PATH).unwrap_err();
        assert!(error
            .to_string()
            .contains("partition entry offset overflows"));
    }

    #[test]
    fn refuses_a_partition_entry_lba_beyond_any_byte_offset() {
        assert!(read_error(1 << 60, 34, 63).contains("partition entry LBA is out of range"));
    }
}
