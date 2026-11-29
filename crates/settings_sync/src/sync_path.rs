use std::fmt;

/// The keys from a document's root down to one of its values.
/// Its text form is a JSON pointer (RFC 6901).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SyncPath(Vec<String>);

impl SyncPath {
    pub fn from_segments<I, S>(segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(segments.into_iter().map(Into::into).collect())
    }

    pub fn parse(pointer: &str) -> Option<Self> {
        let pointer = pointer.strip_prefix('/')?;
        Some(Self(
            pointer
                .split('/')
                .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
                .collect(),
        ))
    }

    pub fn segments(&self) -> &[String] {
        &self.0
    }
}

impl fmt::Display for SyncPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for segment in &self.0 {
            let escaped = segment.replace('~', "~0").replace('/', "~1");
            write!(f, "/{escaped}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_and_display_round_trip() {
        assert_eq!(
            SyncPath::parse("/languages/Rust/tab_size"),
            Some(SyncPath::from_segments(["languages", "Rust", "tab_size"]))
        );
        assert_eq!(SyncPath::parse("proxy"), None);
        assert_eq!(SyncPath::parse(""), None);
        assert_eq!(
            SyncPath::parse("/file_types/C++/~0~1"),
            Some(SyncPath::from_segments(["file_types", "C++", "~/"]))
        );
        let path = SyncPath::from_segments(["a/b", "c~d", ""]);
        assert_eq!(path.to_string(), "/a~1b/c~0d/");
        assert_eq!(SyncPath::parse(&path.to_string()), Some(path));
    }
}
