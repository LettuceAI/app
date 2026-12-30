use std::{
    collections::{BTreeMap, VecDeque},
    fmt, io,
    net::SocketAddr,
    time::Duration,
};

use async_trait::async_trait;
use bincode::Options;
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit},
};
use lettuce_jobs::handle::CancellationToken;
use lettuce_media::{LocalSyncMediaStore, MediaAssetRepository, MediaBlobRepository};
use lettuce_sync::{
    CANONICAL_CHANGE_VERSION, CanonicalChange, CanonicalPayload, CausalFrontier, HybridTimestamp,
    MAX_CANONICAL_PAYLOAD_BYTES, MAX_FRONTIER_DEVICES, MAX_SYNC_BLOB_CHUNK_BYTES,
    SyncBatchAcknowledgement, SyncBlobChunk, SyncChangeBatch, SyncChangeFrame, SyncDeviceId,
    SyncEntity, SyncHello, SyncSessionError, SyncTransferLimits,
};
use lettuce_types::{ContentHash, TimestampMillis};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout_at},
};

use lettuce_settings::{SecretPurpose, SecretRef, SecretStore, SecretValue};
use lettuce_sync::SyncSecretEntry;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    AuthenticatedMediaSyncTransport, AuthenticatedSecretSyncTransport, AuthenticatedSyncTransport,
    MediaSyncTransportError, SecretSyncTransportError, SyncTransportError,
};

const PAIRING_PROTOCOL_VERSION: u32 = 2;
const PAIRING_PAKE_IDENTITY: &[u8] = b"lettuce-sync-pairing-v2";
const MAX_PAIRING_FRAME_BYTES: usize = 1024;
const MAX_SYNC_FRAME_BYTES: usize = MAX_CANONICAL_PAYLOAD_BYTES + 16 * 1024 * 1024;
const MAX_PENDING_FRAMES: usize = 8;
const PAIRING_TIMEOUT: Duration = Duration::from_secs(15);
/// Failed PIN proofs a listener accepts before it refuses every further
/// connection; a new listener brings a fresh PIN.
const MAX_FAILED_PAIRING_ATTEMPTS: u32 = 3;
const HOST_NONCE_PREFIX: [u8; 4] = *b"host";
const CLIENT_NONCE_PREFIX: [u8; 4] = *b"clnt";

#[derive(Clone, PartialEq, Eq)]
pub struct PairingPin(String);

impl PairingPin {
    pub fn new(value: impl Into<String>) -> Result<Self, SyncPeerTransportError> {
        let value = value.into();
        if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(SyncPeerTransportError::InvalidPin);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn generate() -> Self {
        let mut bytes = [0u8; 6];
        OsRng.fill_bytes(&mut bytes);
        let value = bytes
            .into_iter()
            .map(|byte| char::from(b'0' + byte % 10))
            .collect();
        Self(value)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PairingPin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PairingPin([REDACTED])")
    }
}

/// Asks the user of the sharing device whether an authenticated peer may
/// sync, after its hello named it.
#[async_trait]
pub trait SyncPeerApprover: Send + Sync {
    async fn approve(&self, peer: SyncDeviceId, device_name: &str) -> bool;
}

/// A sharing session: one PIN, generated when the listener is bound. Every
/// accepted peer still needs the approver's consent, and after
/// `MAX_FAILED_PAIRING_ATTEMPTS` wrong PIN proofs the listener refuses every
/// connection, so a PIN can be guessed at most that many times; sharing again
/// binds a new listener with a fresh PIN.
#[derive(Debug)]
pub struct SyncTcpListener {
    listener: TcpListener,
    local_device: SyncDeviceId,
    pin: PairingPin,
    failed_attempts: std::sync::atomic::AtomicU32,
}

impl SyncTcpListener {
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn bind(
        address: SocketAddr,
        local_device: SyncDeviceId,
    ) -> Result<Self, SyncPeerTransportError> {
        Self::bind_with_pin(address, local_device, PairingPin::generate()).await
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn bind_with_pin(
        address: SocketAddr,
        local_device: SyncDeviceId,
        pin: PairingPin,
    ) -> Result<Self, SyncPeerTransportError> {
        let listener = TcpListener::bind(address)
            .await
            .map_err(SyncPeerTransportError::Io)?;
        Ok(Self {
            listener,
            local_device,
            pin,
            failed_attempts: std::sync::atomic::AtomicU32::new(0),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, SyncPeerTransportError> {
        self.listener
            .local_addr()
            .map_err(SyncPeerTransportError::Io)
    }

    #[must_use]
    pub fn pin(&self) -> PairingPin {
        self.pin.clone()
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn accept<'a>(
        &self,
        media: Option<&'a dyn SyncBlobSource>,
        approver: &'a dyn SyncPeerApprover,
        cancellation: &CancellationToken,
    ) -> Result<AuthenticatedTcpSyncTransport<'a>, SyncPeerTransportError> {
        use std::sync::atomic::Ordering;
        if self.failed_attempts.load(Ordering::SeqCst) >= MAX_FAILED_PAIRING_ATTEMPTS {
            return Err(SyncPeerTransportError::PairingLocked);
        }
        let (stream, _) = tokio::select! {
            () = cancellation.cancelled() => return Err(SyncPeerTransportError::Cancelled),
            accepted = self.listener.accept() => accepted.map_err(SyncPeerTransportError::Listener)?,
        };
        match authenticate_host(stream, self.local_device, &self.pin, media, cancellation).await {
            Ok(mut transport) => {
                transport.approver = Some(approver);
                Ok(transport)
            }
            Err(SyncPeerTransportError::AuthenticationFailed) => {
                let failed = self.failed_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                tracing::warn!(failed, "a sync pairing attempt used the wrong PIN");
                Err(SyncPeerTransportError::AuthenticationFailed)
            }
            Err(error) => Err(error),
        }
    }
}

pub trait SyncBlobSource: Send + Sync {
    fn read_chunk(
        &self,
        content_hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, SyncBlobSourceError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("sync blob source could not read the requested content")]
pub struct SyncBlobSourceError;

impl<BR, AR> SyncBlobSource for LocalSyncMediaStore<BR, AR>
where
    BR: MediaBlobRepository + Send + Sync,
    AR: MediaAssetRepository + Send + Sync,
{
    fn read_chunk(
        &self,
        content_hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, SyncBlobSourceError> {
        self.read_sync_chunk(content_hash, offset, max_bytes)
            .map_err(|_| SyncBlobSourceError)
    }
}

#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn connect_authenticated_sync<'a>(
    address: SocketAddr,
    local_device: SyncDeviceId,
    pin: &PairingPin,
    media: Option<&'a dyn SyncBlobSource>,
    cancellation: &CancellationToken,
) -> Result<AuthenticatedTcpSyncTransport<'a>, SyncPeerTransportError> {
    let deadline = Instant::now() + PAIRING_TIMEOUT;
    let stream = tokio::select! {
        () = cancellation.cancelled() => return Err(SyncPeerTransportError::Cancelled),
        connected = timeout_at(deadline, TcpStream::connect(address)) => {
            connected
                .map_err(io::Error::from)
                .flatten()
                .map_err(SyncPeerTransportError::Io)?
        }
    };
    timeout_at(
        deadline,
        authenticate_client(stream, local_device, pin, media, cancellation),
    )
    .await
    .map_err(|_| SyncPeerTransportError::PeerStalled)?
}

#[derive(Debug, thiserror::Error)]
pub enum SyncPeerTransportError {
    #[error("pairing PIN must contain exactly six digits")]
    InvalidPin,
    #[error("sync pairing was cancelled")]
    Cancelled,
    #[error("sync pairing proof failed")]
    AuthenticationFailed,
    #[error("sync peer used the local device identity")]
    IdentityMismatch,
    #[error("sync frame exceeded its byte limit")]
    FrameTooLarge,
    #[error("sync peer sent an invalid protocol frame")]
    Protocol,
    #[error("sync peer disconnected")]
    Disconnected,
    #[error("sync peer stopped responding")]
    PeerStalled,
    #[error("sync socket failed")]
    Io(#[source] io::Error),
    #[error("sync listener stopped accepting connections")]
    Listener(#[source] io::Error),
    #[error("too many wrong PINs; share again to get a new PIN")]
    PairingLocked,
    #[error("the other device declined to sync")]
    Declined,
    #[error(
        "sync requires the same LettuceAI version on both devices; the other device runs {peer_app_version}"
    )]
    IncompatibleVersion { peer_app_version: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionRole {
    Host,
    Client,
}

pub struct AuthenticatedTcpSyncTransport<'a> {
    stream: TcpStream,
    peer: SyncDeviceId,
    role: ConnectionRole,
    cipher: ChaCha20Poly1305,
    send_prefix: [u8; 4],
    receive_prefix: [u8; 4],
    send_counter: u64,
    receive_counter: u64,
    media: Option<&'a dyn SyncBlobSource>,
    secrets: Option<&'a dyn SecretStore>,
    served_secrets: BTreeMap<SecretRef, SecretPurpose>,
    pending: VecDeque<SyncWireFrame>,
    approver: Option<&'a dyn SyncPeerApprover>,
    receive_buffer: Vec<u8>,
    read_idle: Option<std::time::Duration>,
}

impl fmt::Debug for AuthenticatedTcpSyncTransport<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthenticatedTcpSyncTransport")
            .field("peer", &self.peer)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl<'a> AuthenticatedTcpSyncTransport<'a> {
    /// Lets the secret phase serve the peer's requests from this store.
    pub fn serve_secrets(&mut self, store: &'a dyn SecretStore) {
        self.secrets = Some(store);
    }
}

impl AuthenticatedTcpSyncTransport<'_> {
    pub(crate) fn enable_read_deadline(&mut self, deadline: std::time::Duration) {
        self.read_idle = Some(deadline);
    }

    pub(crate) async fn wait_for_disconnect(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<(), SyncPeerTransportError> {
        loop {
            let frame = self.receive(cancellation).await?;
            if !matches!(frame, SyncWireFrame::Frontier(_)) || !self.pending.is_empty() {
                return Err(SyncPeerTransportError::Protocol);
            }
            self.pending.push_back(frame);
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn close(&mut self) -> Result<(), SyncPeerTransportError> {
        self.stream
            .shutdown()
            .await
            .map_err(SyncPeerTransportError::Io)
    }

    async fn exchange(
        &mut self,
        local: SyncWireFrame,
        expected: ExpectedFrame,
        cancellation: &CancellationToken,
    ) -> Result<SyncWireFrame, SyncPeerTransportError> {
        match self.role {
            ConnectionRole::Host => {
                self.send(local, cancellation).await?;
                self.receive_expected(expected, cancellation).await
            }
            ConnectionRole::Client => {
                let remote = self.receive_expected(expected, cancellation).await?;
                self.send(local, cancellation).await?;
                Ok(remote)
            }
        }
    }

    async fn receive_expected(
        &mut self,
        expected: ExpectedFrame,
        cancellation: &CancellationToken,
    ) -> Result<SyncWireFrame, SyncPeerTransportError> {
        loop {
            if let Some(index) = self
                .pending
                .iter()
                .position(|frame| expected.matches(frame))
            {
                return self
                    .pending
                    .remove(index)
                    .ok_or(SyncPeerTransportError::Protocol);
            }
            let frame = self.receive(cancellation).await?;
            if matches!(frame, SyncWireFrame::Declined) {
                return Err(SyncPeerTransportError::Declined);
            }
            if let SyncWireFrame::SecretRequest { reference } = frame {
                let value = match (self.secrets, self.served_secrets.get(&reference)) {
                    (Some(store), Some(purpose)) => store.load(&reference, purpose).await.ok(),
                    _ => None,
                };
                let reply = match value {
                    Some(value) => SyncWireFrame::SecretValue {
                        reference,
                        value: WireSecret(value.with(|text| Zeroizing::new(text.to_owned()))),
                    },
                    None => SyncWireFrame::SecretUnavailable { reference },
                };
                self.send(reply, cancellation).await?;
                continue;
            }
            if let SyncWireFrame::BlobRequest {
                content_hash,
                offset,
                max_bytes,
            } = frame
            {
                let source = self.media.ok_or(SyncPeerTransportError::Protocol)?;
                let Ok(bytes) = source.read_chunk(&content_hash, offset, max_bytes) else {
                    self.send(
                        SyncWireFrame::BlobUnavailable { content_hash },
                        cancellation,
                    )
                    .await?;
                    continue;
                };
                let next_offset = offset
                    .checked_add(
                        u64::try_from(bytes.len()).map_err(|_| SyncPeerTransportError::Protocol)?,
                    )
                    .ok_or(SyncPeerTransportError::Protocol)?;
                let complete = if bytes.len() < max_bytes {
                    true
                } else {
                    source
                        .read_chunk(&content_hash, next_offset, 1)
                        .map_err(|_| SyncPeerTransportError::Protocol)?
                        .is_empty()
                };
                self.send(
                    SyncWireFrame::BlobChunk(SyncBlobChunk {
                        content_hash,
                        offset,
                        bytes,
                        complete,
                    }),
                    cancellation,
                )
                .await?;
                continue;
            }
            if expected.matches(&frame) {
                return Ok(frame);
            }
            if matches!(
                frame,
                SyncWireFrame::SecretValue { .. } | SyncWireFrame::SecretUnavailable { .. }
            ) {
                return Err(SyncPeerTransportError::Protocol);
            }
            if self.pending.len() == MAX_PENDING_FRAMES {
                return Err(SyncPeerTransportError::Protocol);
            }
            self.pending.push_back(frame);
        }
    }

    async fn send(
        &mut self,
        frame: SyncWireFrame,
        cancellation: &CancellationToken,
    ) -> Result<(), SyncPeerTransportError> {
        validate_wire_frame(&frame)?;
        let mut plaintext = serialize_bounded(&frame, MAX_SYNC_FRAME_BYTES)?;
        let nonce = frame_nonce(self.send_prefix, self.send_counter);
        self.send_counter = self
            .send_counter
            .checked_add(1)
            .ok_or(SyncPeerTransportError::Protocol)?;
        let encrypted = self
            .cipher
            .encrypt(&nonce, plaintext.as_slice())
            .map_err(|_| SyncPeerTransportError::Protocol);
        plaintext.zeroize();
        let encrypted = encrypted?;
        write_frame(
            &mut self.stream,
            &encrypted,
            MAX_SYNC_FRAME_BYTES,
            cancellation,
        )
        .await
    }

    async fn receive(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<SyncWireFrame, SyncPeerTransportError> {
        let encrypted = read_buffered_frame(
            &mut self.stream,
            &mut self.receive_buffer,
            MAX_SYNC_FRAME_BYTES,
            cancellation,
            self.read_idle,
        )
        .await?;
        let nonce = frame_nonce(self.receive_prefix, self.receive_counter);
        self.receive_counter = self
            .receive_counter
            .checked_add(1)
            .ok_or(SyncPeerTransportError::Protocol)?;
        let mut plaintext = self
            .cipher
            .decrypt(&nonce, encrypted.as_slice())
            .map_err(|_| SyncPeerTransportError::Protocol)?;
        let frame = deserialize_bounded(&plaintext, MAX_SYNC_FRAME_BYTES);
        plaintext.zeroize();
        let frame = frame?;
        validate_wire_frame(&frame)?;
        Ok(frame)
    }
}

#[async_trait]
impl AuthenticatedSyncTransport for AuthenticatedTcpSyncTransport<'_> {
    fn authenticated_peer(&self) -> SyncDeviceId {
        self.peer
    }

    async fn exchange_hello(
        &mut self,
        local: SyncHello,
        cancellation: &CancellationToken,
    ) -> Result<SyncHello, SyncTransportError> {
        let SyncWireFrame::Hello(peer) = self
            .exchange(
                SyncWireFrame::Hello(local),
                ExpectedFrame::Hello,
                cancellation,
            )
            .await
            .map_err(map_sync_error)?
        else {
            return Err(SyncTransportError::Protocol);
        };
        if self.role == ConnectionRole::Host {
            let approver = self.approver.ok_or(SyncTransportError::Declined)?;
            let approval = approver.approve(peer.device_id(), peer.device_name());
            tokio::pin!(approval);
            let approved = tokio::select! {
                () = cancellation.cancelled() => return Err(SyncTransportError::Cancelled),
                approved = &mut approval => approved,
                disconnected = self.wait_for_disconnect(cancellation) => return Err(map_sync_error(disconnected.expect_err("disconnect wait"))),
            };
            if !approved {
                let _ = self.send(SyncWireFrame::Declined, cancellation).await;
                return Err(SyncTransportError::Declined);
            }
        }
        Ok(peer)
    }

    async fn exchange_frontier(
        &mut self,
        local: CausalFrontier,
        cancellation: &CancellationToken,
    ) -> Result<CausalFrontier, SyncTransportError> {
        match self
            .exchange(
                SyncWireFrame::Frontier(local),
                ExpectedFrame::Frontier,
                cancellation,
            )
            .await
            .map_err(map_sync_error)?
        {
            SyncWireFrame::Frontier(value) => Ok(value),
            _ => Err(SyncTransportError::Protocol),
        }
    }

    async fn exchange_changes(
        &mut self,
        local: SyncChangeFrame,
        cancellation: &CancellationToken,
    ) -> Result<SyncChangeFrame, SyncTransportError> {
        match self
            .exchange(
                SyncWireFrame::Changes(local),
                ExpectedFrame::Changes,
                cancellation,
            )
            .await
            .map_err(map_sync_error)?
        {
            SyncWireFrame::Changes(value) => Ok(value),
            _ => Err(SyncTransportError::Protocol),
        }
    }

    async fn exchange_acknowledgement(
        &mut self,
        local: SyncBatchAcknowledgement,
        cancellation: &CancellationToken,
    ) -> Result<SyncBatchAcknowledgement, SyncTransportError> {
        match self
            .exchange(
                SyncWireFrame::Acknowledgement(local),
                ExpectedFrame::Acknowledgement,
                cancellation,
            )
            .await
            .map_err(map_sync_error)?
        {
            SyncWireFrame::Acknowledgement(value) => Ok(value),
            _ => Err(SyncTransportError::Protocol),
        }
    }
}

#[async_trait]
impl AuthenticatedMediaSyncTransport for AuthenticatedTcpSyncTransport<'_> {
    async fn finish_media(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<(), MediaSyncTransportError> {
        match self
            .exchange(
                SyncWireFrame::MediaDone,
                ExpectedFrame::MediaDone,
                cancellation,
            )
            .await
            .map_err(map_media_error)?
        {
            SyncWireFrame::MediaDone => Ok(()),
            _ => Err(MediaSyncTransportError::Protocol),
        }
    }

    async fn fetch_blob_chunk(
        &mut self,
        content_hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
        cancellation: &CancellationToken,
    ) -> Result<Option<SyncBlobChunk>, MediaSyncTransportError> {
        self.send(
            SyncWireFrame::BlobRequest {
                content_hash: content_hash.clone(),
                offset,
                max_bytes,
            },
            cancellation,
        )
        .await
        .map_err(map_media_error)?;
        match self
            .receive_expected(ExpectedFrame::BlobChunk, cancellation)
            .await
            .map_err(map_media_error)?
        {
            SyncWireFrame::BlobChunk(value) => Ok(Some(value)),
            SyncWireFrame::BlobUnavailable {
                content_hash: value,
            } if value == *content_hash => Ok(None),
            _ => Err(MediaSyncTransportError::Protocol),
        }
    }
}

#[async_trait]
impl AuthenticatedSecretSyncTransport for AuthenticatedTcpSyncTransport<'_> {
    async fn exchange_secret_inventory(
        &mut self,
        local: Vec<SyncSecretEntry>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<SyncSecretEntry>, SecretSyncTransportError> {
        self.served_secrets = local
            .iter()
            .filter(|entry| entry.version.is_some())
            .map(|entry| (entry.reference, entry.purpose.clone()))
            .collect();
        match self
            .exchange(
                SyncWireFrame::SecretInventory(local),
                ExpectedFrame::SecretInventory,
                cancellation,
            )
            .await
            .map_err(map_secret_error)?
        {
            SyncWireFrame::SecretInventory(value) => Ok(value),
            _ => Err(SecretSyncTransportError::Protocol),
        }
    }

    async fn fetch_secret(
        &mut self,
        reference: &SecretRef,
        cancellation: &CancellationToken,
    ) -> Result<Option<SecretValue>, SecretSyncTransportError> {
        self.send(
            SyncWireFrame::SecretRequest {
                reference: *reference,
            },
            cancellation,
        )
        .await
        .map_err(map_secret_error)?;
        match self
            .receive_expected(ExpectedFrame::SecretValue, cancellation)
            .await
            .map_err(map_secret_error)?
        {
            SyncWireFrame::SecretValue {
                reference: received,
                value,
            } if received == *reference => SecretValue::new(value.0.as_str())
                .map(Some)
                .map_err(|_| SecretSyncTransportError::Protocol),
            SyncWireFrame::SecretUnavailable {
                reference: received,
            } if received == *reference => Ok(None),
            _ => Err(SecretSyncTransportError::Protocol),
        }
    }

    async fn finish_secrets(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<(), SecretSyncTransportError> {
        let result = self
            .exchange(
                SyncWireFrame::SecretsDone,
                ExpectedFrame::SecretsDone,
                cancellation,
            )
            .await
            .map_err(map_secret_error);
        self.served_secrets.clear();
        match result? {
            SyncWireFrame::SecretsDone => Ok(()),
            _ => Err(SecretSyncTransportError::Protocol),
        }
    }

    fn stop_serving_secrets(&mut self) {
        self.served_secrets.clear();
    }
}

fn map_secret_error(error: SyncPeerTransportError) -> SecretSyncTransportError {
    match error {
        SyncPeerTransportError::Cancelled => SecretSyncTransportError::Cancelled,
        SyncPeerTransportError::Disconnected => SecretSyncTransportError::Disconnected,
        SyncPeerTransportError::PeerStalled => SecretSyncTransportError::PeerStalled,
        _ => SecretSyncTransportError::Protocol,
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum PairingFrame {
    HostChallenge {
        version: u32,
        device: SyncDeviceId,
        challenge: [u8; 32],
        pake: Vec<u8>,
    },
    ClientProof {
        device: SyncDeviceId,
        challenge: [u8; 32],
        pake: Vec<u8>,
        proof: [u8; 32],
    },
    HostProof {
        proof: [u8; 32],
    },
    Rejected,
}

/// A secret value on the wire: zeroized on drop, never printed.
struct WireSecret(Zeroizing<String>);

impl fmt::Debug for WireSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

impl Serialize for WireSecret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for WireSecret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self(Zeroizing::new(value)))
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum SyncWireFrame {
    Hello(SyncHello),
    Frontier(CausalFrontier),
    Changes(SyncChangeFrame),
    Acknowledgement(SyncBatchAcknowledgement),
    MediaDone,
    BlobRequest {
        content_hash: ContentHash,
        offset: u64,
        max_bytes: usize,
    },
    BlobChunk(SyncBlobChunk),
    BlobUnavailable {
        content_hash: ContentHash,
    },
    SecretInventory(Vec<SyncSecretEntry>),
    SecretRequest {
        reference: SecretRef,
    },
    SecretValue {
        reference: SecretRef,
        value: WireSecret,
    },
    SecretUnavailable {
        reference: SecretRef,
    },
    SecretsDone,
    Declined,
}

#[derive(Debug, Clone, Copy)]
enum ExpectedFrame {
    Hello,
    Frontier,
    Changes,
    Acknowledgement,
    MediaDone,
    BlobChunk,
    SecretInventory,
    SecretValue,
    SecretsDone,
}

impl ExpectedFrame {
    fn matches(self, frame: &SyncWireFrame) -> bool {
        matches!(
            (self, frame),
            (Self::Hello, SyncWireFrame::Hello(_))
                | (Self::Frontier, SyncWireFrame::Frontier(_))
                | (Self::Changes, SyncWireFrame::Changes(_))
                | (Self::Acknowledgement, SyncWireFrame::Acknowledgement(_))
                | (Self::MediaDone, SyncWireFrame::MediaDone)
                | (
                    Self::BlobChunk,
                    SyncWireFrame::BlobChunk(_) | SyncWireFrame::BlobUnavailable { .. }
                )
                | (Self::SecretInventory, SyncWireFrame::SecretInventory(_))
                | (
                    Self::SecretValue,
                    SyncWireFrame::SecretValue { .. } | SyncWireFrame::SecretUnavailable { .. }
                )
                | (Self::SecretsDone, SyncWireFrame::SecretsDone)
        )
    }
}

fn configure_keepalive(stream: &TcpStream) -> Result<(), SyncPeerTransportError> {
    let keepalive = socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(15));
    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "visionos",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "windows",
        target_os = "cygwin",
        all(target_os = "wasi", not(target_env = "p1")),
    ))]
    let keepalive = keepalive
        .with_interval(std::time::Duration::from_secs(5))
        .with_retries(3);
    socket2::SockRef::from(stream)
        .set_tcp_keepalive(&keepalive)
        .map_err(SyncPeerTransportError::Io)
}

async fn authenticate_host<'a>(
    mut stream: TcpStream,
    local_device: SyncDeviceId,
    pin: &PairingPin,
    media: Option<&'a dyn SyncBlobSource>,
    cancellation: &CancellationToken,
) -> Result<AuthenticatedTcpSyncTransport<'a>, SyncPeerTransportError> {
    configure_keepalive(&stream)?;
    let mut host_challenge = [0u8; 32];
    OsRng.fill_bytes(&mut host_challenge);
    let (pake, host_message) = start_pake(pin);
    send_plain(
        &mut stream,
        &PairingFrame::HostChallenge {
            version: PAIRING_PROTOCOL_VERSION,
            device: local_device,
            challenge: host_challenge,
            pake: host_message,
        },
        cancellation,
    )
    .await?;
    let PairingFrame::ClientProof {
        device: peer,
        challenge: client_challenge,
        pake: client_message,
        proof,
    } = receive_plain(&mut stream, cancellation).await?
    else {
        return Err(SyncPeerTransportError::Protocol);
    };
    if peer == local_device {
        let _ = send_plain(&mut stream, &PairingFrame::Rejected, cancellation).await;
        return Err(SyncPeerTransportError::IdentityMismatch);
    }
    let Ok(pairing_key) = finish_pake(pake, &client_message) else {
        let _ = send_plain(&mut stream, &PairingFrame::Rejected, cancellation).await;
        return Err(SyncPeerTransportError::AuthenticationFailed);
    };
    let expected = pairing_proof(
        &pairing_key,
        b"client",
        local_device,
        peer,
        &host_challenge,
        &client_challenge,
    );
    if proof != expected {
        let _ = send_plain(&mut stream, &PairingFrame::Rejected, cancellation).await;
        return Err(SyncPeerTransportError::AuthenticationFailed);
    }
    let host_proof = pairing_proof(
        &pairing_key,
        b"host",
        local_device,
        peer,
        &host_challenge,
        &client_challenge,
    );
    send_plain(
        &mut stream,
        &PairingFrame::HostProof { proof: host_proof },
        cancellation,
    )
    .await?;
    Ok(authenticated_transport(
        stream,
        peer,
        ConnectionRole::Host,
        session_key(
            &pairing_key,
            local_device,
            peer,
            &host_challenge,
            &client_challenge,
        ),
        media,
    ))
}

async fn authenticate_client<'a>(
    mut stream: TcpStream,
    local_device: SyncDeviceId,
    pin: &PairingPin,
    media: Option<&'a dyn SyncBlobSource>,
    cancellation: &CancellationToken,
) -> Result<AuthenticatedTcpSyncTransport<'a>, SyncPeerTransportError> {
    configure_keepalive(&stream)?;
    let first = read_frame(&mut stream, MAX_PAIRING_FRAME_BYTES, cancellation).await?;
    let PairingFrame::HostChallenge {
        version,
        device: peer,
        challenge: host_challenge,
        pake: host_message,
    } = deserialize_bounded(&first, MAX_PAIRING_FRAME_BYTES)
        .map_err(|error| legacy_host_version(&first).unwrap_or(error))?
    else {
        return Err(SyncPeerTransportError::Protocol);
    };
    if version != PAIRING_PROTOCOL_VERSION {
        return Err(SyncPeerTransportError::Protocol);
    }
    let (pake, client_message) = start_pake(pin);
    let pairing_key = finish_pake(pake, &host_message)?;
    let mut client_challenge = [0u8; 32];
    OsRng.fill_bytes(&mut client_challenge);
    let proof = pairing_proof(
        &pairing_key,
        b"client",
        peer,
        local_device,
        &host_challenge,
        &client_challenge,
    );
    send_plain(
        &mut stream,
        &PairingFrame::ClientProof {
            device: local_device,
            challenge: client_challenge,
            pake: client_message,
            proof,
        },
        cancellation,
    )
    .await?;
    let PairingFrame::HostProof { proof } = receive_plain(&mut stream, cancellation).await? else {
        return Err(SyncPeerTransportError::AuthenticationFailed);
    };
    let expected = pairing_proof(
        &pairing_key,
        b"host",
        peer,
        local_device,
        &host_challenge,
        &client_challenge,
    );
    if proof != expected {
        return Err(SyncPeerTransportError::AuthenticationFailed);
    }
    Ok(authenticated_transport(
        stream,
        peer,
        ConnectionRole::Client,
        session_key(
            &pairing_key,
            peer,
            local_device,
            &host_challenge,
            &client_challenge,
        ),
        media,
    ))
}

/// The first frame a 2.2.x host sends: its plaintext handshake, with the
/// fixed-width bincode encoding of that release.
#[derive(Deserialize)]
enum LegacyHostFrame {
    Handshake {
        protocol_version: u32,
        app_version: String,
        _device_name: String,
        _device_id: String,
        _salt: [u8; 16],
        _challenge: [u8; 16],
    },
}

/// Recognizes a legacy host by its handshake, so the user learns which
/// version the other device runs instead of a protocol error.
fn legacy_host_version(bytes: &[u8]) -> Option<SyncPeerTransportError> {
    let LegacyHostFrame::Handshake {
        protocol_version,
        app_version,
        ..
    } = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(u64::try_from(MAX_PAIRING_FRAME_BYTES).ok()?)
        .reject_trailing_bytes()
        .deserialize(bytes)
        .ok()?;
    tracing::info!(protocol_version, "a sync host runs a legacy release");
    Some(SyncPeerTransportError::IncompatibleVersion {
        peer_app_version: app_version,
    })
}

fn authenticated_transport<'a>(
    stream: TcpStream,
    peer: SyncDeviceId,
    role: ConnectionRole,
    key: [u8; 32],
    media: Option<&'a dyn SyncBlobSource>,
) -> AuthenticatedTcpSyncTransport<'a> {
    let (send_prefix, receive_prefix) = match role {
        ConnectionRole::Host => (HOST_NONCE_PREFIX, CLIENT_NONCE_PREFIX),
        ConnectionRole::Client => (CLIENT_NONCE_PREFIX, HOST_NONCE_PREFIX),
    };
    AuthenticatedTcpSyncTransport {
        stream,
        peer,
        role,
        cipher: ChaCha20Poly1305::new(Key::from_slice(&key)),
        send_prefix,
        receive_prefix,
        send_counter: 0,
        receive_counter: 0,
        media,
        secrets: None,
        served_secrets: BTreeMap::new(),
        pending: VecDeque::new(),
        approver: None,
        receive_buffer: Vec::new(),
        read_idle: None,
    }
}

/// SPAKE2 over the session PIN: an observer of the handshake learns nothing
/// it can test PIN guesses against, and an active attacker gets one guess per
/// connection, which the listener bounds per PIN.
fn start_pake(pin: &PairingPin) -> (Spake2<Ed25519Group>, Vec<u8>) {
    Spake2::<Ed25519Group>::start_symmetric(
        &Password::new(pin.expose().as_bytes()),
        &Identity::new(PAIRING_PAKE_IDENTITY),
    )
}

fn finish_pake(
    pake: Spake2<Ed25519Group>,
    peer_message: &[u8],
) -> Result<[u8; 32], SyncPeerTransportError> {
    pake.finish(peer_message)
        .ok()
        .and_then(|key| <[u8; 32]>::try_from(key.as_slice()).ok())
        .ok_or(SyncPeerTransportError::AuthenticationFailed)
}

fn pairing_proof(
    key: &[u8; 32],
    role: &[u8],
    host: SyncDeviceId,
    client: SyncDeviceId,
    host_challenge: &[u8; 32],
    client_challenge: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_keyed(key);
    hasher.update(b"lettuce-sync-pairing-proof-v1\0");
    hasher.update(role);
    hasher.update(host.as_uuid().as_bytes());
    hasher.update(client.as_uuid().as_bytes());
    hasher.update(host_challenge);
    hasher.update(client_challenge);
    *hasher.finalize().as_bytes()
}

fn session_key(
    pairing_key: &[u8; 32],
    host: SyncDeviceId,
    client: SyncDeviceId,
    host_challenge: &[u8; 32],
    client_challenge: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("lettuce-sync-session-key-v1");
    hasher.update(pairing_key);
    hasher.update(host.as_uuid().as_bytes());
    hasher.update(client.as_uuid().as_bytes());
    hasher.update(host_challenge);
    hasher.update(client_challenge);
    *hasher.finalize().as_bytes()
}

fn frame_nonce(prefix: [u8; 4], counter: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&prefix);
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    *Nonce::from_slice(&bytes)
}

async fn send_plain<T: Serialize>(
    stream: &mut TcpStream,
    value: &T,
    cancellation: &CancellationToken,
) -> Result<(), SyncPeerTransportError> {
    let bytes = serialize_bounded(value, MAX_PAIRING_FRAME_BYTES)?;
    write_frame(stream, &bytes, MAX_PAIRING_FRAME_BYTES, cancellation).await
}

async fn receive_plain<T: DeserializeOwned>(
    stream: &mut TcpStream,
    cancellation: &CancellationToken,
) -> Result<T, SyncPeerTransportError> {
    let bytes = read_frame(stream, MAX_PAIRING_FRAME_BYTES, cancellation).await?;
    deserialize_bounded(&bytes, MAX_PAIRING_FRAME_BYTES)
}

fn serialize_bounded<T: Serialize>(
    value: &T,
    limit: usize,
) -> Result<Vec<u8>, SyncPeerTransportError> {
    bincode::options()
        .with_limit(u64::try_from(limit).map_err(|_| SyncPeerTransportError::Protocol)?)
        .serialize(value)
        .map_err(|_| SyncPeerTransportError::Protocol)
}

fn deserialize_bounded<T: DeserializeOwned>(
    bytes: &[u8],
    limit: usize,
) -> Result<T, SyncPeerTransportError> {
    bincode::options()
        .with_limit(u64::try_from(limit).map_err(|_| SyncPeerTransportError::Protocol)?)
        .reject_trailing_bytes()
        .deserialize(bytes)
        .map_err(|_| SyncPeerTransportError::Protocol)
}

async fn write_frame(
    stream: &mut TcpStream,
    bytes: &[u8],
    limit: usize,
    cancellation: &CancellationToken,
) -> Result<(), SyncPeerTransportError> {
    if bytes.len() > limit || u32::try_from(bytes.len()).is_err() {
        return Err(SyncPeerTransportError::FrameTooLarge);
    }
    let length = u32::try_from(bytes.len())
        .map_err(|_| SyncPeerTransportError::FrameTooLarge)?
        .to_be_bytes();
    tokio::select! {
        () = cancellation.cancelled() => Err(SyncPeerTransportError::Cancelled),
        result = async {
            stream.write_all(&length).await?;
            stream.write_all(bytes).await?;
            stream.flush().await
        } => result.map_err(map_io),
    }
}

async fn read_frame(
    stream: &mut TcpStream,
    limit: usize,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, SyncPeerTransportError> {
    let mut length = [0u8; 4];
    tokio::select! {
        () = cancellation.cancelled() => return Err(SyncPeerTransportError::Cancelled),
        result = stream.read_exact(&mut length) => result.map_err(map_io)?,
    };
    let length = u32::from_be_bytes(length) as usize;
    if length > limit {
        return Err(SyncPeerTransportError::FrameTooLarge);
    }
    let mut bytes = vec![0u8; length];
    tokio::select! {
        () = cancellation.cancelled() => Err(SyncPeerTransportError::Cancelled),
        result = stream.read_exact(&mut bytes) => result.map(|_| bytes).map_err(map_io),
    }
}

async fn read_buffered_frame(
    stream: &mut TcpStream,
    buffered: &mut Vec<u8>,
    limit: usize,
    cancellation: &CancellationToken,
    idle: Option<std::time::Duration>,
) -> Result<Vec<u8>, SyncPeerTransportError> {
    loop {
        let needed = if buffered.len() < 4 {
            4
        } else {
            let length = u32::from_be_bytes(
                buffered[..4]
                    .try_into()
                    .map_err(|_| SyncPeerTransportError::Protocol)?,
            ) as usize;
            if length > limit {
                return Err(SyncPeerTransportError::FrameTooLarge);
            }
            let needed = 4 + length;
            if buffered.len() == needed {
                let mut frame = std::mem::take(buffered);
                frame.drain(..4);
                return Ok(frame);
            }
            needed
        };
        let mut chunk = [0u8; 8192];
        let capacity = (needed - buffered.len()).min(chunk.len());
        let read = async {
            match idle {
                Some(idle) => tokio::time::timeout(idle, stream.read(&mut chunk[..capacity]))
                    .await
                    .map_err(|_| SyncPeerTransportError::PeerStalled)?
                    .map_err(map_io),
                None => stream.read(&mut chunk[..capacity]).await.map_err(map_io),
            }
        };
        let count = tokio::select! {
            () = cancellation.cancelled() => return Err(SyncPeerTransportError::Cancelled),
            count = read => count?,
        };
        if count == 0 {
            return Err(SyncPeerTransportError::Disconnected);
        }
        buffered.extend_from_slice(&chunk[..count]);
    }
}

fn map_io(error: io::Error) -> SyncPeerTransportError {
    match error.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => SyncPeerTransportError::Disconnected,
        _ => SyncPeerTransportError::Io(error),
    }
}

fn map_sync_error(error: SyncPeerTransportError) -> SyncTransportError {
    match error {
        SyncPeerTransportError::Cancelled => SyncTransportError::Cancelled,
        SyncPeerTransportError::Disconnected => SyncTransportError::Disconnected,
        SyncPeerTransportError::PeerStalled => SyncTransportError::PeerStalled,
        SyncPeerTransportError::Declined => SyncTransportError::Declined,
        _ => SyncTransportError::Protocol,
    }
}

fn map_media_error(error: SyncPeerTransportError) -> MediaSyncTransportError {
    match error {
        SyncPeerTransportError::Cancelled => MediaSyncTransportError::Cancelled,
        SyncPeerTransportError::Disconnected => MediaSyncTransportError::Disconnected,
        SyncPeerTransportError::PeerStalled => MediaSyncTransportError::PeerStalled,
        _ => MediaSyncTransportError::Protocol,
    }
}

fn validate_wire_frame(frame: &SyncWireFrame) -> Result<(), SyncPeerTransportError> {
    match frame {
        SyncWireFrame::Hello(value) => validate_hello(value),
        SyncWireFrame::Frontier(value) => validate_frontier(value),
        SyncWireFrame::Changes(value) => validate_change_frame(value),
        SyncWireFrame::Acknowledgement(value) => validate_frontier(&value.frontier),
        SyncWireFrame::MediaDone => Ok(()),
        SyncWireFrame::BlobRequest {
            content_hash,
            max_bytes,
            ..
        } => {
            if *max_bytes == 0
                || *max_bytes > MAX_SYNC_BLOB_CHUNK_BYTES
                || ContentHash::parse(content_hash.as_str()).as_ref() != Ok(content_hash)
            {
                Err(SyncPeerTransportError::Protocol)
            } else {
                Ok(())
            }
        }
        SyncWireFrame::BlobChunk(value) => value
            .validate(&value.content_hash, value.offset)
            .map_err(|_| SyncPeerTransportError::Protocol),
        SyncWireFrame::BlobUnavailable { .. } => Ok(()),
        SyncWireFrame::SecretInventory(_)
        | SyncWireFrame::Declined
        | SyncWireFrame::SecretRequest { .. }
        | SyncWireFrame::SecretValue { .. }
        | SyncWireFrame::SecretUnavailable { .. }
        | SyncWireFrame::SecretsDone => Ok(()),
    }
}

fn validate_hello(value: &SyncHello) -> Result<(), SyncPeerTransportError> {
    let limits = SyncTransferLimits::new(
        value.limits().max_changes_per_batch(),
        value.limits().max_change_payload_bytes(),
        value.limits().max_batch_payload_bytes(),
    )
    .map_err(|_| SyncPeerTransportError::Protocol)?;
    let validated = SyncHello::new(
        value.app_version(),
        value.protocol_version(),
        value.schema_fingerprint().clone(),
        value.device_id(),
        value.device_name(),
        value.session_id(),
        limits,
    )
    .map_err(|_: SyncSessionError| SyncPeerTransportError::Protocol)?;
    if &validated == value {
        Ok(())
    } else {
        Err(SyncPeerTransportError::Protocol)
    }
}

fn validate_frontier(value: &CausalFrontier) -> Result<(), SyncPeerTransportError> {
    if value.len() > MAX_FRONTIER_DEVICES || value.values().any(|sequence| *sequence == 0) {
        Err(SyncPeerTransportError::Protocol)
    } else {
        Ok(())
    }
}

fn validate_change_frame(value: &SyncChangeFrame) -> Result<(), SyncPeerTransportError> {
    match value {
        SyncChangeFrame::Quiescent { frontier } => validate_frontier(frontier),
        SyncChangeFrame::Batch(batch) => {
            for change in batch.changes() {
                validate_change(change)?;
            }
            let validated = SyncChangeBatch::from_parts(
                batch.batch_id(),
                batch.batch_hash().clone(),
                batch.changes().to_vec(),
                SyncTransferLimits::default(),
            )
            .map_err(|_| SyncPeerTransportError::Protocol)?;
            if &validated == batch {
                Ok(())
            } else {
                Err(SyncPeerTransportError::Protocol)
            }
        }
    }
}

fn validate_change(value: &CanonicalChange) -> Result<(), SyncPeerTransportError> {
    if value.version() != CANONICAL_CHANGE_VERSION {
        return Err(SyncPeerTransportError::Protocol);
    }
    validate_frontier(value.base_frontier())?;
    let payload = value
        .payload()
        .map(|payload| {
            CanonicalPayload::new(
                payload.schema(),
                payload.version(),
                payload.bytes().to_vec(),
            )
        })
        .transpose()
        .map_err(|_| SyncPeerTransportError::Protocol)?;
    let validated = CanonicalChange::new(
        value.id(),
        value.origin_device(),
        value.origin_sequence(),
        HybridTimestamp::new(
            TimestampMillis::new(value.timestamp().wall_time().get()),
            value.timestamp().counter(),
        ),
        value.base_frontier().clone(),
        SyncEntity::new(value.entity().kind(), value.entity().id())
            .map_err(|_| SyncPeerTransportError::Protocol)?,
        value.operation(),
        value.base_revision().cloned(),
        payload,
    )
    .map_err(|_| SyncPeerTransportError::Protocol)?;
    if &validated == value {
        Ok(())
    } else {
        Err(SyncPeerTransportError::Protocol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SyncExchangeCoordinator, SyncExchangeOutcome, SyncHelloCoordinator, SyncMediaCoordinator,
    };
    use lettuce_characters::{
        LifecycleStatus, Persona, PersonaMedia, PersonaMediaLink, PersonaMediaSlot,
        PersonaRepository,
    };
    use lettuce_database::Database;
    use lettuce_media::{
        AssetKind, AssetOrigin, AssetProvenanceV1, IngestRequest, LocalMediaBlobStore,
        MediaAssetRepository, RetentionClass,
    };
    use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
    use lettuce_sync::{LocalChangeJournal, SyncSessionId, negotiate_sync_session};
    use lettuce_types::{OperationId, PersonaId, Revision};

    fn pin(value: &str) -> PairingPin {
        PairingPin::new(value).expect("pairing PIN")
    }

    #[tokio::test(start_paused = true)]
    async fn client_pairing_times_out_after_tcp_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("listener address");
        let pin = pin("123456");
        let cancellation = CancellationToken::new();
        let (client, accepted) = tokio::join!(
            connect_authenticated_sync(address, SyncDeviceId::new(), &pin, None, &cancellation),
            listener.accept(),
        );

        assert!(accepted.is_ok());
        assert!(matches!(client, Err(SyncPeerTransportError::PeerStalled)));
    }

    fn hello(database: &Database, name: &str, session: u128, now: i64) -> SyncHello {
        SyncHelloCoordinator::new(database)
            .build(
                "1.2.3",
                name,
                SyncSessionId::from_uuid(uuid::Uuid::from_u128(session)),
                SyncTransferLimits::default(),
                TimestampMillis::new(now),
            )
            .expect("sync hello")
    }

    struct Approve(bool);

    #[async_trait]
    impl SyncPeerApprover for Approve {
        async fn approve(&self, _: SyncDeviceId, _: &str) -> bool {
            self.0
        }
    }

    const APPROVE: Approve = Approve(true);

    #[tokio::test]
    async fn a_listener_refuses_every_connection_after_three_wrong_pins() {
        let host_device = SyncDeviceId::new();
        let client_device = SyncDeviceId::new();
        let cancellation = CancellationToken::new();
        let listener = SyncTcpListener::bind_with_pin(
            "127.0.0.1:0".parse().expect("address"),
            host_device,
            pin("123456"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr().expect("address");
        for guess in ["000001", "000002", "000003"] {
            let wrong = pin(guess);
            let (host, _) = tokio::join!(
                listener.accept(None, &APPROVE, &cancellation),
                connect_authenticated_sync(address, client_device, &wrong, None, &cancellation)
            );
            assert!(matches!(
                host,
                Err(SyncPeerTransportError::AuthenticationFailed)
            ));
        }
        assert!(matches!(
            listener.accept(None, &APPROVE, &cancellation).await,
            Err(SyncPeerTransportError::PairingLocked)
        ));
    }

    #[tokio::test]
    async fn a_declined_peer_learns_it_was_declined() {
        let host_device = SyncDeviceId::new();
        let client_device = SyncDeviceId::new();
        let cancellation = CancellationToken::new();
        let listener = SyncTcpListener::bind_with_pin(
            "127.0.0.1:0".parse().expect("address"),
            host_device,
            pin("123456"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr().expect("address");
        let client_pin = pin("123456");
        let decline = Approve(false);
        let (host, client) = tokio::join!(
            listener.accept(None, &decline, &cancellation),
            connect_authenticated_sync(address, client_device, &client_pin, None, &cancellation)
        );
        let (mut host, mut client) = (host.expect("host"), client.expect("client"));
        let hello = |device, name| {
            SyncHello::current(
                "1.2.3",
                device,
                name,
                SyncSessionId::new(),
                SyncTransferLimits::default(),
            )
            .expect("hello")
        };
        let (host_hello, client_result) = tokio::join!(
            host.exchange_hello(hello(host_device, "Host"), &cancellation),
            async {
                client
                    .exchange_hello(hello(client_device, "Client"), &cancellation)
                    .await?;
                client
                    .exchange_frontier(CausalFrontier::new(), &cancellation)
                    .await
            }
        );
        assert_eq!(host_hello, Err(SyncTransportError::Declined));
        assert_eq!(client_result, Err(SyncTransportError::Declined));
    }

    #[tokio::test]
    async fn a_legacy_host_is_reported_with_its_version() {
        #[derive(Serialize)]
        enum LegacyFrame {
            Handshake {
                protocol_version: u32,
                app_version: String,
                device_name: String,
                device_id: String,
                salt: [u8; 16],
                challenge: [u8; 16],
            },
        }
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("legacy listener");
        let address = listener.local_addr().expect("legacy address");
        let legacy_host = async {
            let (mut stream, _) = listener.accept().await.expect("legacy accept");
            let bytes = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .serialize(&LegacyFrame::Handshake {
                    protocol_version: 3,
                    app_version: "2.2.5".to_owned(),
                    device_name: "Old phone".to_owned(),
                    device_id: "legacy-device".to_owned(),
                    salt: [1; 16],
                    challenge: [2; 16],
                })
                .expect("legacy handshake");
            stream
                .write_all(&u32::try_from(bytes.len()).expect("length").to_be_bytes())
                .await
                .expect("length");
            stream.write_all(&bytes).await.expect("handshake");
        };
        let cancellation = CancellationToken::new();
        let client_pin = pin("123456");
        let (_, result) = tokio::join!(
            legacy_host,
            connect_authenticated_sync(
                address,
                SyncDeviceId::new(),
                &client_pin,
                None,
                &cancellation
            )
        );
        match result {
            Err(SyncPeerTransportError::IncompatibleVersion { peer_app_version }) => {
                assert_eq!(peer_app_version, "2.2.5");
            }
            other => panic!("expected a version mismatch, got {other:?}"),
        }
    }

    async fn authenticated_pair<'a>(
        host_device: SyncDeviceId,
        client_device: SyncDeviceId,
        host_media: Option<&'a dyn SyncBlobSource>,
        client_media: Option<&'a dyn SyncBlobSource>,
    ) -> (
        AuthenticatedTcpSyncTransport<'a>,
        AuthenticatedTcpSyncTransport<'a>,
    ) {
        let cancellation = CancellationToken::new();
        let listener = SyncTcpListener::bind_with_pin(
            "127.0.0.1:0".parse().expect("address"),
            host_device,
            pin("123456"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr().expect("listener address");
        let client_pin = pin("123456");
        let (host, client) = tokio::join!(
            listener.accept(host_media, &APPROVE, &cancellation),
            connect_authenticated_sync(
                address,
                client_device,
                &client_pin,
                client_media,
                &cancellation,
            )
        );
        (host.expect("host session"), client.expect("client session"))
    }

    async fn secret_round(
        source: &Database,
        target: &Database,
        source_secrets: &lettuce_settings::InMemorySecretStore,
        target_secrets: &lettuce_settings::InMemorySecretStore,
        at: i64,
    ) -> (crate::SecretSyncReport, crate::SecretSyncReport) {
        let source_device = source
            .local_device_id(TimestampMillis::new(at))
            .expect("source device");
        let target_device = target
            .local_device_id(TimestampMillis::new(at))
            .expect("target device");
        let cancellation = CancellationToken::new();
        let (mut host, mut client) =
            authenticated_pair(source_device, target_device, None, None).await;
        host.serve_secrets(source_secrets);
        client.serve_secrets(target_secrets);
        let source_phase = crate::SyncSecretCoordinator::new(source, source_secrets);
        let target_phase = crate::SyncSecretCoordinator::new(target, target_secrets);
        let (sent, received) = tokio::join!(
            source_phase.run(
                &mut host,
                source_device,
                &cancellation,
                TimestampMillis::new(at),
            ),
            target_phase.run(
                &mut client,
                target_device,
                &cancellation,
                TimestampMillis::new(at),
            )
        );
        (sent.expect("source phase"), received.expect("target phase"))
    }

    async fn read_secret(
        store: &lettuce_settings::InMemorySecretStore,
        reference: lettuce_settings::SecretRef,
        purpose: &lettuce_settings::SecretPurpose,
    ) -> String {
        use lettuce_settings::SecretStore;
        store
            .load(&reference, purpose)
            .await
            .expect("load")
            .with(str::to_owned)
    }

    #[tokio::test]
    async fn the_later_key_rotation_wins_whichever_device_syncs_it() {
        use lettuce_settings::{
            InMemorySecretStore, SecretOwnerId, SecretPurpose, SecretRecord, SecretRef,
            SecretStore, SecretValue,
        };
        use lettuce_speech::{AudioProvider, AudioProviderConfig, TtsConfigurationRepository};
        let source = Database::open_in_memory().expect("source");
        let target = Database::open_in_memory().expect("target");
        let reference = SecretRef::new();
        let owner = SecretOwnerId::new();
        let provider = AudioProvider {
            id: lettuce_types::AudioProviderId::new(),
            secret_owner_id: owner,
            label: "ElevenLabs".to_owned(),
            api_key_ref: Some(reference),
            config: AudioProviderConfig::Elevenlabs,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        for database in [&source, &target] {
            database
                .upsert_audio_provider(provider.clone(), None)
                .expect("provider");
        }
        let purpose = SecretPurpose::AudioApiKey { owner };
        let source_secrets = InMemorySecretStore::new();
        let target_secrets = InMemorySecretStore::new();
        source_secrets
            .put(
                SecretRecord::new(reference, purpose.clone()),
                SecretValue::new("xi-first").expect("value"),
                None,
            )
            .await
            .expect("source key");
        secret_round(&source, &target, &source_secrets, &target_secrets, 10).await;
        for (store, value, written) in [
            (&source_secrets, "xi-monday", 300),
            (&target_secrets, "xi-wednesday", 500),
        ] {
            let generation = store
                .status(&reference, &purpose)
                .await
                .expect("status")
                .generation;
            store
                .put(
                    SecretRecord::new(reference, purpose.clone()),
                    SecretValue::new(value).expect("value"),
                    Some(generation),
                )
                .await
                .expect("rotate");
            store
                .set_written_at(&reference, Some(TimestampMillis::new(written)))
                .expect("written at");
        }
        secret_round(&source, &target, &source_secrets, &target_secrets, 1_000).await;
        for store in [&source_secrets, &target_secrets] {
            assert_eq!(
                read_secret(store, reference, &purpose).await,
                "xi-wednesday"
            );
        }
    }

    #[tokio::test]
    async fn secret_phase_copies_missing_and_rotated_keys_into_the_secret_store() {
        use lettuce_settings::{
            InMemorySecretStore, SecretOwnerId, SecretPurpose, SecretRecord, SecretRef,
            SecretStore, SecretValue,
        };
        use lettuce_speech::{AudioProvider, AudioProviderConfig, TtsConfigurationRepository};
        let source = Database::open_in_memory().expect("source");
        let target = Database::open_in_memory().expect("target");
        let reference = SecretRef::new();
        let owner = SecretOwnerId::new();
        let provider = AudioProvider {
            id: lettuce_types::AudioProviderId::new(),
            secret_owner_id: owner,
            label: "ElevenLabs".to_owned(),
            api_key_ref: Some(reference),
            config: AudioProviderConfig::Elevenlabs,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        for database in [&source, &target] {
            database
                .upsert_audio_provider(provider.clone(), None)
                .expect("provider");
        }
        let purpose = SecretPurpose::AudioApiKey { owner };
        let source_secrets = InMemorySecretStore::new();
        let target_secrets = InMemorySecretStore::new();
        source_secrets
            .put(
                SecretRecord::new(reference, purpose.clone()),
                SecretValue::new("xi-first").expect("value"),
                None,
            )
            .await
            .expect("source key");
        let (_, received) =
            secret_round(&source, &target, &source_secrets, &target_secrets, 10).await;
        assert_eq!(received.received, 1);
        assert_eq!(
            read_secret(&target_secrets, reference, &purpose).await,
            "xi-first"
        );
        let (sent, received) =
            secret_round(&source, &target, &source_secrets, &target_secrets, 20).await;
        assert_eq!((sent.received, received.received), (0, 0));

        let generation = source_secrets
            .status(&reference, &purpose)
            .await
            .expect("status")
            .generation;
        source_secrets
            .put(
                SecretRecord::new(reference, purpose.clone()),
                SecretValue::new("xi-rotated").expect("value"),
                Some(generation),
            )
            .await
            .expect("rotate");
        let (_, received) =
            secret_round(&source, &target, &source_secrets, &target_secrets, 30).await;
        assert_eq!(received.received, 1);
        assert_eq!(
            read_secret(&target_secrets, reference, &purpose).await,
            "xi-rotated"
        );
        assert_eq!(
            read_secret(&source_secrets, reference, &purpose).await,
            "xi-rotated"
        );

        for database in [&source, &target] {
            let stored = database
                .get_audio_provider(provider.id)
                .expect("provider")
                .expect("present");
            database
                .delete_audio_provider(provider.id, stored.revision)
                .expect("delete provider");
        }
        secret_round(&source, &target, &source_secrets, &target_secrets, 40).await;
        for store in [&source_secrets, &target_secrets] {
            assert_eq!(
                store
                    .status(&reference, &purpose)
                    .await
                    .expect("status")
                    .state,
                lettuce_settings::SecretState::Missing
            );
        }
    }

    #[tokio::test]
    async fn pairing_rejects_wrong_pin_duplicate_identity_and_oversized_frame() {
        let host_device = SyncDeviceId::new();
        let client_device = SyncDeviceId::new();
        let cancellation = CancellationToken::new();
        let cancelled_listener = SyncTcpListener::bind_with_pin(
            "127.0.0.1:0".parse().expect("address"),
            host_device,
            pin("123456"),
        )
        .await
        .expect("cancelled listener");
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            cancelled_listener.accept(None, &APPROVE, &cancelled).await,
            Err(SyncPeerTransportError::Cancelled)
        ));
        let listener = SyncTcpListener::bind_with_pin(
            "127.0.0.1:0".parse().expect("address"),
            host_device,
            pin("123456"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr().expect("address");
        let wrong_pin = pin("654321");
        let (host, client) = tokio::join!(
            listener.accept(None, &APPROVE, &cancellation),
            connect_authenticated_sync(address, client_device, &wrong_pin, None, &cancellation,)
        );
        assert!(matches!(
            host,
            Err(SyncPeerTransportError::AuthenticationFailed)
        ));
        assert!(matches!(
            client,
            Err(SyncPeerTransportError::AuthenticationFailed)
        ));

        let listener = SyncTcpListener::bind_with_pin(
            "127.0.0.1:0".parse().expect("address"),
            host_device,
            pin("123456"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr().expect("address");
        let client_pin = pin("123456");
        let (host, client) = tokio::join!(
            listener.accept(None, &APPROVE, &cancellation),
            connect_authenticated_sync(address, host_device, &client_pin, None, &cancellation,)
        );
        assert!(matches!(
            host,
            Err(SyncPeerTransportError::IdentityMismatch)
        ));
        assert!(matches!(
            client,
            Err(SyncPeerTransportError::AuthenticationFailed)
        ));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("raw listener");
        let address = listener.local_addr().expect("raw address");
        let raw_server = async {
            let (mut stream, _) = listener.accept().await.expect("raw accept");
            stream
                .write_all(
                    &u32::try_from(MAX_PAIRING_FRAME_BYTES + 1)
                        .expect("length")
                        .to_be_bytes(),
                )
                .await
                .expect("oversized length");
        };
        let client_pin = pin("123456");
        let raw_client =
            connect_authenticated_sync(address, client_device, &client_pin, None, &cancellation);
        let (_, result) = tokio::join!(raw_server, raw_client);
        assert!(matches!(result, Err(SyncPeerTransportError::FrameTooLarge)));

        let (mut host, mut client) =
            authenticated_pair(host_device, client_device, None, None).await;
        let host_hello = SyncHello::current(
            "1.2.3",
            host_device,
            "Host",
            SyncSessionId::new(),
            SyncTransferLimits::default(),
        )
        .expect("host hello");
        let false_client_hello = SyncHello::current(
            "1.2.3",
            SyncDeviceId::new(),
            "Client",
            SyncSessionId::new(),
            SyncTransferLimits::default(),
        )
        .expect("false client hello");
        let (received_client, received_host) = tokio::join!(
            host.exchange_hello(host_hello.clone(), &cancellation),
            client.exchange_hello(false_client_hello, &cancellation),
        );
        assert_eq!(
            negotiate_sync_session(
                &host_hello,
                &received_client.expect("client hello"),
                host.authenticated_peer(),
            ),
            Err(SyncSessionError::AuthenticatedIdentityMismatch)
        );
        assert_eq!(received_host.expect("host hello").device_id(), host_device);
    }

    fn paths(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("sync-tcp-{label}-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("media root");
        let database = root.join("state.sqlite3");
        (root, database)
    }

    fn ingest_store(
        root: &std::path::Path,
        database: &std::path::Path,
    ) -> LocalMediaBlobStore<Database, Database> {
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(root).expect("snapshot"))
            .expect("authority");
        LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            Database::open(database).expect("blob database"),
            Database::open(database).expect("asset database"),
        )
    }

    fn sync_store(
        root: &std::path::Path,
        database: &std::path::Path,
    ) -> LocalSyncMediaStore<Database, Database> {
        LocalSyncMediaStore::open(
            root.join("platform-v2/media-blobs"),
            Database::open(database).expect("blob database"),
            Database::open(database).expect("asset database"),
        )
        .expect("sync media store")
    }

    #[tokio::test]
    async fn loopback_peers_defer_persona_media_and_converge_after_the_media_phase() {
        let (source_root, source_path) = paths("source");
        let (target_root, target_path) = paths("target");
        let source = Database::open(&source_path).expect("source database");
        let target = Database::open(&target_path).expect("target database");
        let ingest = ingest_store(&source_root, &source_path);
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&2_u32.to_be_bytes());
        bytes.extend_from_slice(&3_u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(b"shared loopback persona bytes");
        let avatar = ingest
            .ingest(
                bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::AvatarOriginal,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("avatar");
        let design = ingest
            .ingest(
                bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::Illustration,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("design reference");
        assert_eq!(avatar.blob.id, design.blob.id);
        let persona = PersonaRepository::create(
            &source,
            Persona {
                id: PersonaId::new(),
                status: LifecycleStatus::Active,
                title: "Loopback persona".into(),
                description: "Carries shared media".into(),
                intro: None,
                nickname: None,
                design_description: None,
                avatar_crop: None,
                image_recommendation: None,
                media: PersonaMedia {
                    links: vec![
                        PersonaMediaLink {
                            asset_id: avatar.asset.id,
                            slot: PersonaMediaSlot::Avatar,
                            ordinal: 0,
                        },
                        PersonaMediaLink {
                            asset_id: design.asset.id,
                            slot: PersonaMediaSlot::DesignReference,
                            ordinal: 0,
                        },
                    ],
                },
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(10),
                updated_at: TimestampMillis::new(10),
            },
        )
        .expect("persona");
        let source_hello = hello(&source, "Source", 100, 11);
        let target_hello = hello(&target, "Target", 101, 11);
        let (mut source_transport, mut target_transport) = authenticated_pair(
            source_hello.device_id(),
            target_hello.device_id(),
            None,
            None,
        )
        .await;
        let cancellation = CancellationToken::new();
        let source_exchange = SyncExchangeCoordinator::new(&source);
        let target_exchange = SyncExchangeCoordinator::new(&target);
        let (source_result, target_result) = tokio::join!(
            source_exchange.run(
                source_hello,
                &mut source_transport,
                &cancellation,
                TimestampMillis::new(12),
            ),
            async {
                let result = target_exchange
                    .run(
                        target_hello,
                        &mut target_transport,
                        &cancellation,
                        TimestampMillis::new(12),
                    )
                    .await;
                target_transport
                    .close()
                    .await
                    .expect("close pending session");
                result
            }
        );
        assert!(matches!(
            target_result,
            Ok(SyncExchangeOutcome::Complete(_))
        ));
        assert!(matches!(
            source_result,
            Ok(SyncExchangeOutcome::Complete(_))
        ));
        assert!(
            PersonaRepository::get(&target, persona.id)
                .expect("target persona read")
                .is_none()
        );
        drop(target);

        let target = Database::open(&target_path).expect("reopen target database");
        let source_store = sync_store(&source_root, &source_path);
        let target_store = sync_store(&target_root, &target_path);
        let source_hello = hello(&source, "Source", 200, 20);
        let target_hello = hello(&target, "Target", 201, 20);
        let (mut source_transport, mut target_transport) = authenticated_pair(
            source_hello.device_id(),
            target_hello.device_id(),
            Some(&source_store),
            Some(&target_store),
        )
        .await;
        let source_flow = async {
            SyncMediaCoordinator::new(&source, &source_store)
                .run(
                    &mut source_transport,
                    &cancellation,
                    TimestampMillis::new(21),
                )
                .await
                .expect("source media");
            SyncExchangeCoordinator::new(&source)
                .run(
                    source_hello,
                    &mut source_transport,
                    &cancellation,
                    TimestampMillis::new(22),
                )
                .await
        };
        let target_flow = async {
            let report = SyncMediaCoordinator::new(&target, &target_store)
                .run(
                    &mut target_transport,
                    &cancellation,
                    TimestampMillis::new(21),
                )
                .await
                .expect("target media");
            assert_eq!(report.received_assets, 2);
            assert_eq!(report.received_blobs, 1);
            SyncExchangeCoordinator::new(&target)
                .run(
                    target_hello,
                    &mut target_transport,
                    &cancellation,
                    TimestampMillis::new(22),
                )
                .await
        };
        let (source_result, target_result) = tokio::join!(source_flow, target_flow);
        assert!(matches!(
            source_result,
            Ok(SyncExchangeOutcome::Complete(_))
        ));
        assert!(matches!(
            target_result,
            Ok(SyncExchangeOutcome::Complete(_))
        ));
        assert_eq!(
            PersonaRepository::get(&target, persona.id).expect("target persona"),
            Some(persona)
        );
        let target_avatar = MediaAssetRepository::get(&target, avatar.asset.id)
            .expect("target avatar")
            .expect("avatar exists");
        let target_design = MediaAssetRepository::get(&target, design.asset.id)
            .expect("target design")
            .expect("design exists");
        assert_eq!(target_avatar.blob_id, target_design.blob_id);
        assert_eq!(
            target_store
                .read_sync_chunk(&avatar.blob.content_hash, 0, bytes.len())
                .expect("target bytes"),
            bytes
        );
        assert_eq!(
            source
                .outbound_changes(
                    &target.local_frontier().expect("target frontier"),
                    256,
                    16 * 1024 * 1024,
                )
                .expect("source replay")
                .changes
                .len(),
            0
        );
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn both_roles_configure_keepalive_before_first_read() {
        for host in [true, false] {
            let (stream, _peer) = sockets().await;
            let socket = socket2::SockRef::from(&stream)
                .try_clone()
                .expect("duplicate socket");
            let cancellation = CancellationToken::new();
            let pin = PairingPin::new("123456").expect("pin");
            let device = SyncDeviceId::new();
            let handshake = async {
                if host {
                    authenticate_host(stream, device, &pin, None, &cancellation).await
                } else {
                    authenticate_client(stream, device, &pin, None, &cancellation).await
                }
            };
            tokio::pin!(handshake);
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(handshake.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert!(socket.keepalive().expect("keepalive"), "host={host}");
            assert_eq!(
                socket.tcp_keepalive_time().expect("time"),
                std::time::Duration::from_secs(15),
                "host={host}"
            );
            assert_eq!(
                socket.tcp_keepalive_interval().expect("interval"),
                std::time::Duration::from_secs(5),
                "host={host}"
            );
            assert_eq!(
                socket.tcp_keepalive_retries().expect("retries"),
                3,
                "host={host}"
            );
        }
    }

    use std::time::Duration;

    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let connect = TcpStream::connect(listener.local_addr().expect("address"));
        let (client, host) = tokio::join!(connect, listener.accept());
        (client.expect("client"), host.expect("host").0)
    }

    #[tokio::test]
    async fn stalled_transfer_has_a_typed_read_deadline() {
        let (_peer, mut socket) = sockets().await;
        let mut buffered = Vec::new();
        let error = read_buffered_frame(
            &mut socket,
            &mut buffered,
            1024,
            &CancellationToken::new(),
            Some(Duration::from_millis(20)),
        )
        .await
        .expect_err("stalled");
        assert!(matches!(error, SyncPeerTransportError::PeerStalled));
    }

    #[tokio::test]
    async fn approval_wait_has_no_deadline_and_partial_frame_survives_start() {
        let (mut peer, mut socket) = sockets().await;
        peer.write_all(&[0, 0]).await.expect("partial prefix");
        let mut buffered = Vec::new();
        let cancellation = CancellationToken::new();
        let read = read_buffered_frame(&mut socket, &mut buffered, 1024, &cancellation, None);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read)
                .await
                .is_err()
        );
        assert_eq!(buffered, vec![0, 0]);
        peer.write_all(&[0, 3, 1, 2, 3])
            .await
            .expect("remaining frame");
        assert_eq!(
            read_buffered_frame(
                &mut socket,
                &mut buffered,
                1024,
                &cancellation,
                Some(Duration::from_millis(20))
            )
            .await
            .expect("resume frame"),
            vec![1, 2, 3]
        );
        assert!(buffered.is_empty());
    }

    #[tokio::test]
    async fn every_read_byte_resets_the_idle_deadline() {
        let (mut peer, mut socket) = sockets().await;
        let sender = tokio::spawn(async move {
            for byte in [0, 0, 0, 3, 1, 2, 3] {
                peer.write_all(&[byte]).await.expect("byte");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let mut buffered = Vec::new();
        assert_eq!(
            read_buffered_frame(
                &mut socket,
                &mut buffered,
                1024,
                &CancellationToken::new(),
                Some(Duration::from_millis(50))
            )
            .await
            .expect("active transfer"),
            vec![1, 2, 3]
        );
        sender.await.expect("sender");
    }
}
