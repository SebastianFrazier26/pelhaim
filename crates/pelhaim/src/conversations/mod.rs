//! M3c saved conversations (spec §5): everything under `<data_dir>/conversations`, 0700/0600.

pub mod forget;
pub mod live;
pub mod perms;
pub mod read;
mod retention;
pub mod window;
pub mod writer;

pub use writer::{
    Clock, ConvCmd, ConvHandle, ConvIndexOp, ConvInit, IndexSink, RESET_MARKER, UNSORTED_PROJECT,
    WriterCfg, apply_ops, command_channel, line_channel, record_json,
};

/// `<data_dir>/conversations`.
pub fn root(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("conversations")
}
