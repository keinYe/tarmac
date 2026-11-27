use std::io;
use std::path::PathBuf;

/// Errors of the platform layer. Messages match v3 where v3 had one.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0} is unavailable")]
    Unavailable(&'static str),

    // Local transport.
    #[error("existing socket path is not an owned socket")]
    NotOwnedSocket,
    #[error("an active listener owns the socket")]
    ActiveListener,
    #[error("socket liveness is unknown")]
    LivenessUnknown(#[source] io::Error),
    #[error("socket changed during recovery")]
    SocketChanged,
    #[error("another live daemon owns this data directory")]
    AddressInUse,

    // Data directory & lease.
    #[error("data directory must be an owned directory")]
    NotPrivateDataDir,
    #[error("daemon leases must be an owned private directory")]
    NotPrivateLeaseDir,
    #[error("unrecognized tarmac runtime marker")]
    UnrecognizedRuntimeMarker,
    #[error("invalid tarmac runtime marker")]
    InvalidRuntimeMarker,
    #[error("socket exists without tarmac ownership marker")]
    SocketWithoutMarker,
    #[error("unrecognized daemon lease entry")]
    UnrecognizedLeaseEntry,
    #[error("invalid daemon lease owner")]
    InvalidLeaseOwner,
    #[error("daemon lease ownership changed")]
    LeaseOwnershipChanged,
    #[error("daemon lease ticket space exhausted")]
    LeaseSpaceExhausted,
    #[error("cannot verify daemon lease process identity")]
    CannotVerifyProcessIdentity,

    // Shell startup files.
    #[error("invalid shell startup plan")]
    InvalidPlan,
    #[error("backup directory must be absolute")]
    RelativeBackupDir,
    #[error("{} is not a regular file", .0.display())]
    NotRegularFile(PathBuf),
    #[error("{} is too large to review", .0.display())]
    TooLarge(PathBuf),
    #[error("{} changed since plan; review it again", .0.display())]
    ChangedSincePlan(PathBuf),
    #[error("{} is owned by another user", .0.display())]
    ForeignOwner(PathBuf),
    #[error("{} plan does not match its content", .0.display())]
    PlanMismatch(PathBuf),
    #[error("{} changed while applying; left unchanged", .0.display())]
    ChangedWhileApplying(PathBuf),
}
