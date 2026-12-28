//! The conversation feed (M3c): adapters hand each raw line to an optional channel. Nothing
//! here opens, writes, renames or deletes a file; the writer lives in the binary.

use std::path::PathBuf;

use pelhaim_core::conversation::ConvKind;
use pelhaim_core::{SessionKey, Tool, TrainId};
use tokio::sync::mpsc;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Origin {
    Observe {
        tool: Tool,
        source: PathBuf,
        /// `(dev, ino)` of the file the offsets belong to.
        identity: Option<(u64, u64)>,
        /// The line's first byte in the source file.
        offset: u64,
        /// The byte just past the line's newline.
        end: u64,
    },
    /// A launched train's (or the planner's) CLI stream. `train` lets the writer hold a Codex
    /// train's lines until its thread id names the key; the planner has none.
    Launch {
        kind: ConvKind,
        train: Option<TrainId>,
    },
    Owner,
    Console,
}

/// One line as received, without its newline. An observe line with an empty `line` and
/// offset 0 marks a source reset.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RawLine {
    pub origin: Origin,
    pub key: Option<SessionKey>,
    pub line: Vec<u8>,
}

pub type ConvSink = mpsc::Sender<RawLine>;
