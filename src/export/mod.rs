use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use md5::{Digest, Md5};
use tokio::io::AsyncWriteExt;

use crate::editor::{
    AsyncEditorEventHandler, EditorEvent, EditorEventHandler, Report, ReportCommand,
};
use crate::options::{ExportOptions, UpdateOptions};
use crate::path::validate_rel_dir_path_ref;
use crate::textdelta::{TextDeltaApplierFile, TextDeltaApplierFileSync};
use crate::{RaSvnClient, RaSvnSession, SvnError};

mod api;
mod externals;
mod fs;
mod history;
mod materialize;
mod shared;
#[cfg(test)]
mod tests;
mod tokio_fs;
mod translate;

pub use fs::FsEditor;
pub use tokio_fs::TokioFsEditor;
