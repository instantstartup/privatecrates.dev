//! How the log writes an error.

/// An error as the log writes it: its Display, then each source's, joined by ": ". Never Debug, which prints every
/// field. Each cause is written once because an error type's Display leaves its source out, which
/// `tests/it/log_fields.rs` checks; an error wrapping a dependency's that writes its own cause (as sqlx's do) holds it
/// as Display text and exposes no `source()`.
pub(crate) struct LogChain<'a>(pub(crate) &'a dyn std::error::Error);

impl std::fmt::Display for LogChain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(f, ": {error}")?;
            source = error.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|l| l as _)
        }
    }

    #[test]
    fn writes_each_cause_once_in_order() {
        let inner = Layer("inner", None);
        let middle = Layer("middle", Some(Box::new(inner)));
        let outer = Layer("outer", Some(Box::new(middle)));
        assert_eq!(LogChain(&outer).to_string(), "outer: middle: inner");
        assert_eq!(LogChain(&Layer("alone", None)).to_string(), "alone");
    }
}
