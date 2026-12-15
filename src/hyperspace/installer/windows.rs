use std::{borrow::Cow, fs::File, io::Cursor, path::Path};

use anyhow::{Context, Result};
use zip::ZipArchive;

use crate::bps;

pub fn install(ftl: &Path, zip: &mut ZipArchive<Cursor<Vec<u8>>>, patch_data: Option<&[u8]>) -> Result<()> {
    let dlls: Vec<_> = zip
        .file_names()
        .filter_map(Result::ok)
        .map(Cow::into_owned)
        .filter(|x| x.ends_with(".dll"))
        .collect();

    for dll in dlls {
        let dest = ftl.join(Path::new(&dll).file_name().unwrap());
        let mut src = zip.by_name(&dll)?;

        if !dest.try_exists()? || dest.metadata()?.len() != src.size() {
            let filename = dest.file_name().unwrap().to_str().unwrap();
            log::info!("Extracting {filename}");
            File::create(&dest)
                .and_then(|mut f| std::io::copy(&mut src, &mut f))
                .with_context(|| format!("Failed to write {filename}"))?;
        }
    }

    if let Some(patch_data) = patch_data {
        let current_size = ftl
            .join("FTLGame.exe")
            .metadata()
            .context("Failed to stat FTLGame.exe")?
            .len();
        let patch = bps::Patch::open(patch_data).context("Failed to parse executable patch")?;
        if current_size != patch.target_size as u64 {
            let source = std::fs::read(ftl.join("FTLGame.exe")).context("Failed to read FTLGame.exe")?;
            let mut out = Vec::new();

            log::info!("Patching FTLGame.exe executable");
            patch.patch(&mut out, &source).context("Failed to patch FTLGame.exe")?;

            std::fs::write(ftl.join("FTLGame_orig.exe"), &source).context("Failed to write FTLGame_orig.exe")?;
            std::fs::write(ftl.join("FTLGame.exe"), &out).context("Failed to write FTLGame.exe")?;
        }
    }

    Ok(())
}

pub fn disable(ftl: &Path) -> Result<()> {
    if ftl.join("FTLGame_orig.exe").try_exists()? {
        std::fs::rename(ftl.join("FTLGame_orig.exe"), ftl.join("FTLGame.exe"))?;
    }

    if ftl.join("xinput1_4.dll").try_exists()? {
        std::fs::remove_file(ftl.join("xinput1_4.dll"))?;
    }

    Ok(())
}
