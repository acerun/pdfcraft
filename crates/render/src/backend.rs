//! Viewer parser policy and error mapping; independent from a generic importer's defaults.

use std::sync::Arc;

use craft_pdf::syntax::{Cancellation, DecryptionError, LoadPdfError, Pdf};

use crate::OpenError;
use crate::parsed::RenderCancel;

fn open_options() -> craft_pdf::OpenOptions {
    // The existing viewer accepts an already-loaded input without a fixed byte cap.
    // File/link entry points keep their own policies; stream decoding remains bounded.
    craft_pdf::OpenOptions { max_input_bytes: usize::MAX, ..Default::default() }
}

fn map_open_error(error: craft_pdf::OpenError, password: Option<&str>) -> OpenError {
    match error {
        craft_pdf::OpenError::Load(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
            if password.is_some() {
                OpenError::WrongPassword
            } else {
                OpenError::NeedsPassword
            }
        }
        craft_pdf::OpenError::Load(LoadPdfError::Decryption(other)) => OpenError::Unsupported(format!("encryption not supported: {other:?}")),
        craft_pdf::OpenError::Load(LoadPdfError::Invalid) => OpenError::Invalid("no readable page tree or cross-reference data was found".into()),
        craft_pdf::OpenError::BackendPanic => OpenError::Invalid("the parser crashed".into()),
        other => OpenError::Invalid(other.to_string()),
    }
}

pub(crate) fn open(bytes: Arc<Vec<u8>>, password: Option<&str>) -> Result<Pdf, OpenError> {
    open_cancellable(bytes, password, None)
}

pub(crate) fn open_cancellable(bytes: Arc<Vec<u8>>, password: Option<&str>, cancel: Option<&RenderCancel>) -> Result<Pdf, OpenError> {
    let options = open_options();
    let Some(cancel) = cancel else {
        return craft_pdf::open_with_options(bytes, password, &options).map_err(|error| map_open_error(error, password));
    };
    if cancel.is_cancelled() {
        return Err(OpenError::Cancelled);
    }
    let token = cancel.clone();
    let cancellation = Cancellation::new(move || token.poll_into_flag());
    craft_pdf::open_with_options_and_cancel(bytes, password, &options, &cancellation).map_err(|error| match error {
        craft_pdf::CancellableOpenError::Cancelled => OpenError::Cancelled,
        craft_pdf::CancellableOpenError::Open(inner) => map_open_error(inner, password),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_policy_does_not_inherit_the_small_importer_input_limit() {
        let size = (1usize << 30) + 1;
        assert!(craft_pdf::check_input_size(size).is_err());
        assert!(craft_pdf::check_input_size_with(size, &open_options()).is_ok());
    }

    #[test]
    fn open_cancellable_stops_immediately_when_already_cancelled() {
        let cancel = RenderCancel::none();
        cancel.cancel();
        let err = open_cancellable(Arc::new(Vec::new()), None, Some(&cancel)).err().expect("cancelled");
        assert!(matches!(err, OpenError::Cancelled));
    }
}
