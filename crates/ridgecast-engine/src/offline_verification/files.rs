//! Bind sampled values to their decoder's actual input, even across renames.
use super::{CancellationToken, ExpectedFile};
use crate::engine::{download_tracker, local_raster::LocalRasterStore};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    rc::Rc,
};

type Stamp = (u64, std::time::SystemTime);

#[derive(Default)]
struct Inputs {
    opened: BTreeMap<PathBuf, (Stamp, String)>,
    surfaces: BTreeSet<PathBuf>,
    local: Rc<LocalRasterStore>,
}

thread_local! {
    static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
}

/// All source selection and decoder opens run on the same inspection worker.
/// Ordinary provider use and area inventory do not pay the hashing cost.
pub(super) fn capture<R>(check: impl FnOnce() -> R) -> R {
    struct Restore(Option<Inputs>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INPUTS.replace(self.0.take());
        }
    }
    let _restore = Restore(INPUTS.replace(Some(Inputs::default())));
    check()
}

fn stamp(metadata: std::fs::Metadata) -> io::Result<Stamp> {
    Ok((metadata.len(), metadata.modified()?))
}

fn hash(file: &mut File, size: u64) -> io::Result<String> {
    let mut buffer = vec![0; 256 * 1024];
    let mut hash = Sha256::new();
    let mut remaining = size;
    while remaining > 0 {
        if !download_tracker::current_task_active() {
            return Err(io::Error::other("Verification canceled."));
        }
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])?;
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Fingerprint the same handle passed to the decoder. A separate open after
/// sampling could associate an evicted decoder's values with its replacement.
pub(crate) fn open_source(path: &Path) -> io::Result<File> {
    if !INPUTS.with_borrow(Option::is_some) {
        return File::open(path);
    }
    let changed = || io::Error::other("File changed during verification.");
    let before = stamp(path.metadata()?)?;
    let mut file = File::open(path)?;
    if stamp(file.metadata()?)? != before {
        return Err(changed());
    }
    let digest = hash(&mut file, before.0)?;
    file.rewind()?;
    if stamp(file.metadata()?)? != before || stamp(path.metadata()?)? != before {
        return Err(changed());
    }
    INPUTS.with_borrow_mut(|inputs| {
        if let Some(inputs) = inputs {
            let first = inputs
                .opened
                .entry(path.to_owned())
                .or_insert_with(|| (before, digest.clone()));
            if first.0 != before || first.1 != digest {
                return Err(changed());
            }
        }
        Ok(file)
    })
}

pub(crate) fn local_surfaces() -> Option<Rc<LocalRasterStore>> {
    INPUTS.with_borrow(|inputs| inputs.as_ref().map(|i| i.local.clone()))
}

pub(crate) fn surface_files(paths: impl Iterator<Item = PathBuf>) {
    INPUTS.with_borrow_mut(|inputs| {
        if let Some(inputs) = inputs {
            inputs.surfaces.extend(paths);
        }
    });
}

/// Keep only sources selected by a probe or used to restore a surface.
#[derive(Default)]
pub(crate) struct Files(BTreeSet<(&'static str, PathBuf)>);

impl Files {
    pub(crate) fn record(&mut self, layer: &'static str, path: PathBuf) {
        self.0.insert((layer, path));
    }

    pub(super) fn digest(
        mut self,
        cancel: &CancellationToken,
    ) -> Result<Vec<ExpectedFile>, String> {
        let inputs = INPUTS.take().ok_or("No active source inspection.")?;
        for path in inputs.surfaces {
            self.record("measured_surfaces", path);
        }
        let mut files = Vec::new();
        for (layer, path) in &self.0 {
            cancel.check()?;
            let changed = || format!("{layer} file changed during verification. Check again.");
            let (before, digest) = inputs.opened.get(path).ok_or_else(changed)?;
            let mut file = File::open(path).map_err(|_| changed())?;
            if file.metadata().and_then(stamp).ok() != Some(*before)
                || hash(&mut file, before.0).map_err(|_| changed())? != *digest
            {
                cancel.check()?;
                return Err(changed());
            }
            files.push(ExpectedFile {
                layer: (*layer).into(),
                path_sha256: format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes())),
                content_sha256: digest.clone(),
            });
        }
        // The first file might have been removed while a later file was hashed.
        for (layer, path) in &self.0 {
            cancel.check()?;
            if path.metadata().and_then(stamp).ok() != inputs.opened.get(path).map(|i| i.0) {
                return Err(format!(
                    "{layer} file changed during verification. Check again."
                ));
            }
        }
        Ok(files)
    }
}
