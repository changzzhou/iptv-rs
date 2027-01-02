//! HLS relay data plane: actors, ffmpeg producers, hold-back writer and
//! segment storage.

pub mod channel_actor;
pub mod copy_cache;
pub mod error;
pub mod output_profile;
pub mod producer;
pub mod registry;
pub mod segment_store;
pub mod sequence_state;
pub mod ts_validate;

pub use channel_actor::{
    ActiveSourceSnapshot, ChannelHandle, ChannelSnapshot, EnsureError, PlaylistWaitError,
};
pub use error::{ErrorAction, ErrorClass};
pub use output_profile::{CopyFingerprint, OutputFingerprint, VideoStrategy};
pub use registry::Registry;
pub use sequence_state::SequenceStateStore;
