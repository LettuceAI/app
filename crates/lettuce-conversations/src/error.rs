use lettuce_types::Revision;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    #[error("revision must be at least one")]
    ZeroRevision,
    #[error("{field} must not be blank")]
    Blank { field: &'static str },
    #[error("{field} exceeds its authored-content bound")]
    TooLarge { field: &'static str },
    #[error("{field} has more than {max} items")]
    TooMany { field: &'static str, max: usize },
    #[error("{field} contains a duplicate")]
    Duplicate { field: &'static str },
    #[error("{field} contains an invalid value")]
    InvalidValue { field: &'static str },
    #[error("{field} has an invalid reference")]
    InvalidReference { field: &'static str },
    #[error("{field} has an unsupported version {version}")]
    UnsupportedVersion { field: &'static str, version: u32 },
    #[error("{field} has an invalid timestamp order")]
    InvalidTimestampOrder { field: &'static str },
    #[error("{field} violates an aggregate invariant")]
    Invariant { field: &'static str },
    #[error("{field} has an illegal lifecycle transition")]
    IllegalTransition { field: &'static str },
    #[error("{field} is outside the supported bound")]
    OutOfBounds { field: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConversationRepositoryError {
    #[error("conversation record was not found")]
    NotFound,
    #[error("the expected conversation revision is stale")]
    StaleRevision {
        expected: Revision,
        actual: Revision,
    },
    #[error("the conversation mutation conflicts with current state")]
    Conflict,
    #[error("the target generation attempt already has a job")]
    JobAlreadyAttached,
    #[error("the job is already owned by another generation attempt")]
    JobInUse,
    #[error("branch-owned work is still active")]
    Busy,
    #[error("the conversation has a dependent record")]
    Dependency,
    #[error("the conversation operation is invalid")]
    Invalid(#[from] ValidationError),
    #[error("a conversation artifact reference could not be verified")]
    ArtifactReference(#[source] crate::ArtifactError),
    #[error("the conversation operation is unsupported: {reason}")]
    Unsupported { reason: &'static str },
    #[error("conversation storage is unavailable: {reason}")]
    Storage { reason: String },
}

pub const COMPANION_DELETE_ONLY_LAST: &str =
    "only the last message of a companion chat can be deleted";
pub const COMPANION_EDIT_ONLY_LAST: &str =
    "only the last message of a companion chat can be edited";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConversationServiceError {
    #[error("conversation operation is invalid")]
    Invalid(#[from] ValidationError),
    #[error("conversation repository failed")]
    Repository(#[from] ConversationRepositoryError),
    #[error("conversation dependency failed")]
    Dependency,
    #[error("conversation operation is unsupported")]
    Unsupported,
}
