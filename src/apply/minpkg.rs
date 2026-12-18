use std::io::{BufWriter, Seek, SeekFrom, Write};

use anyhow::{Context, Result, anyhow, bail};
use log::trace;

use crate::{apply::ApplyStage, vfs::VirtualFile};

fn write_path_region<'a, 'vfs>(
    output: &mut BufWriter<std::fs::File>,
    max_length: u32,
    files: &[(&'a str, &'a VirtualFile<'vfs>)],
) -> std::io::Result<Vec<u32>> {
    let mut offsets = Vec::with_capacity(files.len());
    let mut current_offset = 0;

    for &(name, _) in files.iter() {
        let next_offset = current_offset + (name.len() + 1) as u64;
        assert!(next_offset <= u64::from(max_length));
        output.write_all(name.as_bytes())?;
        output.write_all(&[0])?;
        offsets.push(current_offset as u32);
        current_offset = next_offset;
    }

    Ok(offsets)
}

fn write_data_region<'a, 'vfs: 'a>(
    output: &mut BufWriter<std::fs::File>,
    on_progress: &mut dyn FnMut(ApplyStage),
    entry_count: usize,
    initial_offset: u64,
    files: &[(&'a str, &'a VirtualFile<'vfs>)],
) -> Result<Vec<(u32, u32)>> {
    let mut offsets = Vec::with_capacity(entry_count);
    let mut current_offset = initial_offset;

    for (i, &(name, vf)) in files.iter().enumerate() {
        if current_offset > u64::from(u32::MAX) {
            bail!("Data offset would exceed 2^32-1 bytes");
        }

        on_progress(ApplyStage::Packing {
            file_idx: i,
            files_total: entry_count,
        });
        trace!("Writing data of {vf:?} as {name}");

        let written = vf
            .with_read(|reader| std::io::copy(reader, output))
            .with_context(|| format!("Failed to copy {name} from {vf:?}"))?;
        if written > u64::from(u32::MAX) {
            bail!("Data size would exceed 2^32-1 bytes");
        }

        offsets.push((current_offset as u32, written as u32));
        current_offset += written;
    }

    Ok(offsets)
}

pub fn write_pkg_from_files<'a, 'vfs: 'a>(
    output: &mut BufWriter<std::fs::File>,
    on_progress: &mut dyn FnMut(ApplyStage),
    files: &mut [(&'a str, &'a VirtualFile<'vfs>)],
) -> Result<()> {
    output.write_all(silpkg::base::MAGIC)?;
    output.write_all(&(silpkg::base::HEADER_SIZE as u16).to_be_bytes())?;
    output.write_all(&(silpkg::base::ENTRY_SIZE as u16).to_be_bytes())?;

    let entry_count = files.len();
    let entry_count32 = u32::try_from(entry_count).map_err(|_| anyhow!("More than 2^32-1 files"))?;
    let path_region_size = files.iter().map(|(name, _)| name.len() + 1).sum::<usize>();
    let path_region_size32 = u32::try_from(path_region_size)
        .ok()
        .filter(|&x| x < (1 << 24))
        .context("Path region would not fit in 2^24-1 bytes")?;
    output.write_all(&entry_count32.to_be_bytes())?;
    output.write_all(&path_region_size32.to_be_bytes())?;

    let entry_list_offset = silpkg::base::HEADER_SIZE;
    let path_region_offset = entry_list_offset + u64::from(entry_count32) * silpkg::base::ENTRY_SIZE;
    let data_region_offset = path_region_offset + u64::from(path_region_size32);
    output.get_mut().set_len(data_region_offset)?;

    for &(name, _) in files.iter() {
        if !name.is_ascii() {
            bail!("Illegal non-ascii name {name:?}")
        }
    }
    files.sort_by_cached_key(|(name, _)| silpkg::base::pkg_path_hash(name));

    output.seek(SeekFrom::Start(data_region_offset))?;
    let data_offsets = write_data_region(output, on_progress, entry_count, data_region_offset, files)?;

    on_progress(ApplyStage::Packing {
        file_idx: entry_count,
        files_total: entry_count,
    });

    trace!("Populating path region of ftl.dat");
    output.seek(SeekFrom::Start(path_region_offset))?;
    let path_offsets = write_path_region(output, path_region_size32, files)?;
    assert_eq!(output.stream_position()?, data_region_offset);

    assert_eq!(data_offsets.len(), entry_count);
    assert_eq!(path_offsets.len(), entry_count);

    trace!("Populating entry list of ftl.dat");
    output.seek(SeekFrom::Start(entry_list_offset))?;
    for ((&(name, _), (data_offset, data_size)), path_offset) in
        std::iter::zip(std::iter::zip(files.iter(), data_offsets), path_offsets)
    {
        let hash = if name.is_ascii() {
            silpkg::base::pkg_path_hash(name)
        } else {
            // 🧌
            0
        };
        output.write_all(&hash.to_be_bytes())?;
        // This has flags ORed in, we set no flags (no compression).
        output.write_all(&path_offset.to_be_bytes())?;
        output.write_all(&data_offset.to_be_bytes())?;
        // compressed size
        output.write_all(&data_size.to_be_bytes())?;
        // uncompressed size
        output.write_all(&data_size.to_be_bytes())?;
    }
    assert_eq!(output.stream_position()?, path_region_offset);

    Ok(())
}
