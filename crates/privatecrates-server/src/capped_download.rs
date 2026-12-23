//! A download read as [`std::io::Read`] on a blocking thread, one chunk at a time, so that what it leaves in memory
//! is what its reader keeps, not the download. One past its cap is refused whole, never cut short.

use std::io::{self, Read};

use bytes::{Buf, Bytes};

/// A download past its cap: the caller's error type takes it in through `From`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TooLarge {
    pub(crate) max_bytes: u64,
}

/// The next chunk of a download, `None` at its end.
type NextChunk<E> = Box<dyn FnMut() -> Result<Option<Bytes>, E> + Send>;

/// A capped download whose chunks fail with `E`, the cap among its failures through `E: From<TooLarge>`.
pub(crate) struct CappedDownload<E> {
    next_chunk: NextChunk<E>,
    max_bytes: u64,
    received: u64,
    pending: Bytes,
    /// Why the download stopped: [`Read`] answers only an `io::Error`, so the typed one waits here for
    /// [`Self::into_error`].
    error: Option<E>,
}

impl<E: From<TooLarge>> CappedDownload<E> {
    /// A download of `declared` bytes, when its response said, refused at once when that is past `max_bytes`.
    pub(crate) fn new(
        declared: Option<u64>,
        max_bytes: u64,
        next_chunk: impl FnMut() -> Result<Option<Bytes>, E> + Send + 'static,
    ) -> Result<Self, E> {
        if declared.is_some_and(|n| n > max_bytes) {
            return Err(TooLarge { max_bytes }.into());
        }
        Ok(Self {
            next_chunk: Box::new(next_chunk),
            max_bytes,
            received: 0,
            pending: Bytes::new(),
            error: None,
        })
    }

    /// Why a read failed, when the download failed rather than what read it: the call, or the cap.
    pub(crate) fn into_error(self) -> Option<E> {
        self.error
    }
}

impl<E: From<TooLarge>> Read for CappedDownload<E> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pending.is_empty() {
            if self.error.is_some() {
                return Err(io::Error::other("the download failed"));
            }
            match (self.next_chunk)() {
                Ok(Some(chunk)) => {
                    self.received += chunk.len() as u64;
                    if self.received > self.max_bytes {
                        self.error = Some(
                            TooLarge {
                                max_bytes: self.max_bytes,
                            }
                            .into(),
                        );
                    } else {
                        self.pending = chunk;
                    }
                }
                Ok(None) => return Ok(0),
                Err(e) => self.error = Some(e),
            }
        }
        let n = out.len().min(self.pending.len());
        out[..n].copy_from_slice(&self.pending[..n]);
        self.pending.advance(n);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: u64 = 10;

    /// The chunks' own failures, beside the cap.
    #[derive(Debug, PartialEq, Eq)]
    enum Failed {
        Cap(TooLarge),
        Chunk,
    }

    impl From<TooLarge> for Failed {
        fn from(e: TooLarge) -> Self {
            Self::Cap(e)
        }
    }

    /// A download of `chunks`, its length declared or not.
    fn download(
        declared: Option<u64>,
        chunks: &[&'static [u8]],
    ) -> Result<CappedDownload<Failed>, Failed> {
        let mut chunks = chunks
            .iter()
            .map(|c| Bytes::from_static(c))
            .collect::<Vec<_>>()
            .into_iter();
        CappedDownload::new(declared, CAP, move || Ok(chunks.next()))
    }

    /// Reads it whole: its bytes, or the typed error that stopped it.
    fn read_all(download: Result<CappedDownload<Failed>, Failed>) -> Result<Vec<u8>, Failed> {
        let mut download = download?;
        let mut out = Vec::new();
        match download.read_to_end(&mut out) {
            Ok(_) => Ok(out),
            Err(_) => Err(download.into_error().expect("a typed error")),
        }
    }

    #[test]
    fn a_download_past_its_cap_is_refused_whole() {
        let at_cap: &[&[u8]] = &[b"01234", b"56789"];
        let past_cap: &[&[u8]] = &[b"01234", b"56789", b"x"];
        let cases = [
            ("declared at the cap", Some(CAP), at_cap, true),
            ("undeclared at the cap", None, at_cap, true),
            ("declared past the cap", Some(CAP + 1), past_cap, false),
            ("undeclared past the cap", None, past_cap, false),
            // A length that lies: the bytes received are what count.
            (
                "declared at the cap, sent past it",
                Some(CAP),
                past_cap,
                false,
            ),
        ];
        for (case, declared, chunks, accepted) in cases {
            match read_all(download(declared, chunks)) {
                Ok(bytes) => {
                    assert!(accepted, "{case}: accepted");
                    assert_eq!(bytes, chunks.concat(), "{case}");
                }
                Err(e) => {
                    assert!(!accepted, "{case}: refused: {e:?}");
                    assert_eq!(e, Failed::Cap(TooLarge { max_bytes: CAP }), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_failed_chunk_is_its_typed_error() {
        let mut chunks = vec![Ok(Some(Bytes::from_static(b"01"))), Err(Failed::Chunk)].into_iter();
        let download = CappedDownload::new(None, CAP, move || chunks.next().unwrap_or(Ok(None)));
        assert_eq!(read_all(download), Err(Failed::Chunk));
    }
}
