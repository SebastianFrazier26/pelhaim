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
    /// train's lines until its thread id names the key; the planner has none. `project` names
    /// the folder while the board has no train for the session (the planner's).
    Launch {
        kind: ConvKind,
        train: Option<TrainId>,
        project: Option<String>,
    },
    /// What pelhaim wrote to a train: held by `train`, as launch lines are, until the key is
    /// known.
    Owner {
        train: Option<TrainId>,
    },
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

/// Sends `line`, awaiting room (the writer always drains). A gone writer turns the feed off.
pub(crate) async fn feed(sink: &mut Option<ConvSink>, line: RawLine) {
    if let Some(s) = sink
        && s.send(line).await.is_err()
    {
        *sink = None;
    }
}

/// A stdout line as the sink gets it: without its newline and one trailing `\r`.
pub(crate) fn strip_newline(buf: &[u8]) -> Vec<u8> {
    let line = buf.strip_suffix(b"\n").unwrap_or(buf);
    line.strip_suffix(b"\r").unwrap_or(line).to_vec()
}
