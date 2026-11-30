use zgui_static_core::files::FilePrefixes;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub(crate) enum FileAccess {
    #[default]
    Denied,
    Live(Arc<FilePrefixes>),
    Fixture(Arc<BTreeMap<String, Arc<[u8]>>>),
}

impl FileAccess {
    pub(crate) fn live(prefixes: &[String]) -> Self {
        Self::Live(Arc::new(FilePrefixes::new(prefixes)))
    }

    pub(crate) fn fixtures(
        prefixes: &[String],
        files: impl IntoIterator<Item = (String, Arc<[u8]>)>,
    ) -> Self {
        let prefixes = FilePrefixes::new(prefixes);
        Self::Fixture(Arc::new(files.into_iter().filter(|(uri, _)| prefixes.permits(uri)).collect()))
    }

    pub(crate) fn permits(&self, uri: &str) -> bool {
        match self {
            Self::Denied => false,
            Self::Live(prefixes) => prefixes.permits(uri),
            Self::Fixture(files) => files.contains_key(uri),
        }
    }

    pub(crate) fn fixture(&self, uri: &str) -> Option<Arc<[u8]>> {
        match self {
            Self::Fixture(files) => files.get(uri).cloned(),
            _ => None,
        }
    }

    /// The lexical grant is resolved again here, on the worker that opens the file.
    pub(crate) fn read_live(&self, uri: &str) -> io::Result<Vec<u8>> {
        let Self::Live(prefixes) = self else {
            return Err(denied(uri));
        };
        prefixes.read(uri)
    }
}

pub(crate) fn denied(uri: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("image source is not an authorized file URI: {uri}"),
    )
}
