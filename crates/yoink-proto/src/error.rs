//! Errors returned by the frame codec. Messages never echo peer bytes:
//! they carry only lengths and fixed descriptions.

/// Why a frame could not be encoded or decoded.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum CodecError {
    /// The declared or actual payload length is over the channel's
    /// bound (control: [`crate::MAX_CONTROL_FRAME_BYTES`]; input:
    /// [`crate::MAX_INPUT_FRAME_BYTES`]).
    #[error("frame length {0} exceeds the channel's limit")]
    FrameTooLarge(u32),
    /// The buffer ends before the frame does.
    #[error("incomplete frame: need {needed} more bytes")]
    Incomplete {
        /// How many more bytes are needed to make progress.
        needed: usize,
    },
    /// The payload is not a valid message, or has trailing bytes.
    #[error("decode failed")]
    Decode,
    /// The message could not be serialised.
    #[error("encode failed")]
    Encode,
    /// The message breaks a protocol limit (invariant I8).
    #[error("validation failed: {0}")]
    Invalid(&'static str),
}
