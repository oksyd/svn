use crate::svndiff::SvndiffVersion;
use crate::{Capability, RaSvnSession, SvnError};

/// Svndiff version selection for [`super::CommitBuilder`].
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SvndiffMode {
    /// Select the best supported version for the current server.
    #[default]
    Auto,
    /// Emit svndiff0 (no secondary compression).
    V0,
    /// Emit svndiff1 (zlib-compressed sections).
    V1,
    /// Emit svndiff2 (LZ4-compressed sections).
    V2,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FileContentMode {
    AddOrReplace,
    Add,
    Replace,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DirCreateMode {
    Ensure,
    Add,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CopyKind {
    Any,
    File,
    Dir,
}

#[derive(Default)]
pub(super) struct TokenGen {
    next_dir: u64,
    next_file: u64,
}

impl TokenGen {
    pub(super) fn dir(&mut self) -> String {
        self.next_dir += 1;
        format!("d{}", self.next_dir)
    }

    pub(super) fn file(&mut self) -> String {
        self.next_file += 1;
        format!("f{}", self.next_file)
    }
}

impl SvndiffMode {
    pub(super) fn resolve(self, session: &RaSvnSession) -> Result<SvndiffVersion, SvnError> {
        match self {
            Self::Auto | Self::V2 if session.has_capability(Capability::AcceptsSvndiff2) => {
                Ok(SvndiffVersion::V2)
            }
            Self::Auto | Self::V1 if session.has_capability(Capability::Svndiff1) => {
                Ok(SvndiffVersion::V1)
            }
            Self::Auto | Self::V0 => Ok(SvndiffVersion::V0),
            Self::V1 => Err(SvnError::Protocol(
                "server does not support svndiff1".into(),
            )),
            Self::V2 => Err(SvnError::Protocol(
                "server does not support svndiff2".into(),
            )),
        }
    }
}
