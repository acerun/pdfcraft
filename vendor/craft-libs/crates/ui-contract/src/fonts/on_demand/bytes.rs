//! A candidate font file's bytes. A CJK collection is about 20 MB of which an interface draws a few dozen glyphs, so
//! on Windows the file is mapped read-only: only the pages touched take memory, shared with every other program that
//! maps the font. Elsewhere, and when mapping fails, the file is read.

use std::ops::Deref;
use std::path::{Path, PathBuf};

use egui::FontData;

/// Smaller files are read: mapping one saves nothing, and keeps the file open.
#[cfg(windows)]
const MAP_FROM_BYTES: u64 = 1 << 20;

/// The bytes of one font file, while the loader checks it.
pub(super) enum FontBytes {
    Owned(Vec<u8>),
    /// Not registered yet: unmapped when the loader rejects the file.
    #[cfg(windows)]
    Mapped(winsafe::FileMapped),
    /// Registered before; see [`registered`].
    #[cfg(windows)]
    Registered(&'static [u8]),
}

/// The files mapped for egui, which keeps a face's bytes for as long as the fonts are installed. A mapping is kept for
/// the life of the program, once per file, so reinstalling the fonts (a language change) maps nothing again.
#[cfg(windows)]
fn registered() -> std::sync::MutexGuard<'static, Vec<(PathBuf, &'static [u8])>> {
    static FILES: std::sync::Mutex<Vec<(PathBuf, &'static [u8])>> = std::sync::Mutex::new(Vec::new());
    FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl FontBytes {
    /// Opens `path`, a file of `len` bytes; `None` when it can't be read.
    pub(super) fn open(path: &Path, len: u64) -> Option<Self> {
        #[cfg(not(windows))]
        let _ = len;
        #[cfg(windows)]
        if len >= MAP_FROM_BYTES {
            if let Some((_, bytes)) = registered().iter().find(|(file, _)| file == path) {
                return Some(Self::Registered(bytes));
            }
            // Opened without write sharing, so the file can't change under the mapping.
            if let Some(mapped) = path.to_str().and_then(|path| winsafe::FileMapped::open(path, winsafe::FileAccess::ExistingReadOnly).ok()) {
                return Some(Self::Mapped(mapped));
            }
        }
        std::fs::read(path).ok().map(Self::Owned)
    }

    /// The bytes as egui font data; `path` is the file they came from.
    pub(super) fn into_font_data(self, path: PathBuf) -> FontData {
        #[cfg(not(windows))]
        let _ = path;
        match self {
            Self::Owned(bytes) => FontData::from_owned(bytes),
            #[cfg(windows)]
            Self::Mapped(mapped) => {
                let bytes = Box::leak(Box::new(mapped)).as_slice();
                registered().push((path, bytes));
                FontData::from_static(bytes)
            }
            #[cfg(windows)]
            Self::Registered(bytes) => FontData::from_static(bytes),
        }
    }
}

impl Deref for FontBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            #[cfg(windows)]
            Self::Mapped(mapped) => mapped.as_slice(),
            #[cfg(windows)]
            Self::Registered(bytes) => bytes,
        }
    }
}
