use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use zeroize::{Zeroize as _, Zeroizing};

pub mod display;

pub const CONTROL_PIPE_ENV: &str = "IRONRDP_WTS_CONTROL_PIPE";
pub const DEFAULT_CONTROL_PIPE_NAME: &str = "IronRdpWtsControl";
pub const DEFAULT_MAX_FRAME_SIZE: usize = 64 * 1024;

/// The version of the control-pipe protocol between the provider DLL and the companion service.
///
/// Every command and every answer carries it, and each side refuses a message with another version or
/// none, so a provider and a service built from different commits fail with a clear error instead of
/// misreading each other. Raise it whenever a [`ProviderCommand`] or [`ServiceEvent`] changes.
pub const CONTROL_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderCommand {
    StartListen {
        listener_name: String,
        #[serde(default)]
        port: Option<u16>,
    },
    StopListen {
        listener_name: String,
    },
    WaitForIncoming {
        listener_name: String,
        timeout_ms: u32,
        #[serde(default)]
        port: Option<u16>,
    },
    AcceptConnection {
        connection_id: u32,
    },
    CloseConnection {
        connection_id: u32,
    },
    /// Retrieve the CredSSP-derived plaintext credentials for a connection.
    ///
    /// The provider DLL calls this after `AcceptConnection` and before `GetUserCredentials` is
    /// invoked by RDS, so that the companion service can relay the credentials it captured during
    /// the NLA handshake back to the provider.
    GetConnectionCredentials {
        connection_id: u32,
    },
    GetRemoteAppSettings {
        connection_id: u32,
    },
    /// Notify the companion service of the session ID for a connection.
    ///
    /// The provider DLL calls this when WTS invokes `NotifySessionId`, so the companion can
    /// target the correct session for desktop capture instead of guessing via console/enumeration.
    SetCaptureSessionId {
        connection_id: u32,
        session_id: u32,
    },
    /// Notify the companion service that the WDDM IDD driver has been loaded for a session.
    ///
    /// The companion service consumes this signal to correlate provider session assignment with
    /// IDD readiness diagnostics. The companion service does not receive a usable driver handle
    /// (handles are process-local).
    NotifyIddDriverLoaded {
        session_id: u32,
    },
    OpenVirtualChannel {
        connection_id: u32,
        session_id: u32,
        endpoint_name: String,
        /// Whether the endpoint is a static virtual channel.
        ///
        /// A frame from a provider that predates the field opens a dynamic channel.
        #[serde(default)]
        static_channel: bool,
    },
}

impl ProviderCommand {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::StartListen { .. } => "start_listen",
            Self::StopListen { .. } => "stop_listen",
            Self::WaitForIncoming { .. } => "wait_for_incoming",
            Self::AcceptConnection { .. } => "accept_connection",
            Self::CloseConnection { .. } => "close_connection",
            Self::GetConnectionCredentials { .. } => "get_connection_credentials",
            Self::GetRemoteAppSettings { .. } => "get_remote_app_settings",
            Self::SetCaptureSessionId { .. } => "set_capture_session_id",
            Self::NotifyIddDriverLoaded { .. } => "notify_idd_driver_loaded",
            Self::OpenVirtualChannel { .. } => "open_virtual_channel",
        }
    }
}

/// `Debug` is written by hand: [`ServiceEvent::ConnectionCredentials`] carries a password.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServiceEvent {
    Ack,
    ListenerStarted {
        listener_name: String,
    },
    ListenerStopped {
        listener_name: String,
    },
    IncomingConnection {
        listener_name: String,
        connection_id: u32,
        peer_addr: Option<String>,
    },
    NoIncoming,
    ConnectionReady {
        connection_id: u32,
    },
    RemoteAppSettings {
        connection_id: u32,
        settings: Option<RemoteAppSettings>,
    },
    ConnectionBroken {
        connection_id: u32,
        reason: String,
    },
    /// Plaintext credentials obtained from the CredSSP/NLA handshake for a connection.
    ///
    /// Returned in response to [`ProviderCommand::GetConnectionCredentials`].  The provider DLL
    /// stores these and returns them from `IWRdsProtocolConnection::GetUserCredentials` so that
    /// Winlogon can create a real interactive session.
    ConnectionCredentials {
        connection_id: u32,
        username: String,
        domain: String,
        password: String,
    },
    /// No CredSSP credentials are available for the requested connection.
    ///
    /// The companion service returns this when it has not yet completed the NLA handshake or when
    /// the connection is not known.  The provider should fall back to showing the logon dialog.
    NoCredentials {
        connection_id: u32,
    },
    VirtualChannelReady {
        pipe_name: String,
    },
    Error {
        message: String,
    },
}

impl core::fmt::Debug for ServiceEvent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Ack => f.write_str("Ack"),
            Self::ListenerStarted { listener_name } => f
                .debug_struct("ListenerStarted")
                .field("listener_name", listener_name)
                .finish(),
            Self::ListenerStopped { listener_name } => f
                .debug_struct("ListenerStopped")
                .field("listener_name", listener_name)
                .finish(),
            Self::IncomingConnection {
                listener_name,
                connection_id,
                peer_addr,
            } => f
                .debug_struct("IncomingConnection")
                .field("listener_name", listener_name)
                .field("connection_id", connection_id)
                .field("peer_addr", peer_addr)
                .finish(),
            Self::NoIncoming => f.write_str("NoIncoming"),
            Self::ConnectionReady { connection_id } => f
                .debug_struct("ConnectionReady")
                .field("connection_id", connection_id)
                .finish(),
            Self::RemoteAppSettings {
                connection_id,
                settings,
            } => f
                .debug_struct("RemoteAppSettings")
                .field("connection_id", connection_id)
                .field("settings", settings)
                .finish(),
            Self::ConnectionBroken { connection_id, reason } => f
                .debug_struct("ConnectionBroken")
                .field("connection_id", connection_id)
                .field("reason", reason)
                .finish(),
            // No field: the user name and domain identify the user, and the password is secret.
            Self::ConnectionCredentials { .. } => f.debug_struct("ConnectionCredentials").finish_non_exhaustive(),
            Self::NoCredentials { connection_id } => f
                .debug_struct("NoCredentials")
                .field("connection_id", connection_id)
                .finish(),
            Self::VirtualChannelReady { pipe_name } => f
                .debug_struct("VirtualChannelReady")
                .field("pipe_name", pipe_name)
                .finish(),
            Self::Error { message } => f.debug_struct("Error").field("message", message).finish(),
        }
    }
}

impl ServiceEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ack => "ack",
            Self::ListenerStarted { .. } => "listener_started",
            Self::ListenerStopped { .. } => "listener_stopped",
            Self::IncomingConnection { .. } => "incoming_connection",
            Self::NoIncoming => "no_incoming",
            Self::ConnectionReady { .. } => "connection_ready",
            Self::RemoteAppSettings { .. } => "remote_app_settings",
            Self::ConnectionBroken { .. } => "connection_broken",
            Self::ConnectionCredentials { .. } => "connection_credentials",
            Self::NoCredentials { .. } => "no_credentials",
            Self::VirtualChannelReady { .. } => "virtual_channel_ready",
            Self::Error { .. } => "error",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteAppSettings {
    pub enabled: bool,
    pub client_rail_support_level: Option<u32>,
    pub window_capability_set: Option<Vec<u8>>,
    #[serde(default)]
    pub client_info_flags: u32,
    #[serde(default)]
    pub performance_flags: u32,
    #[serde(default)]
    pub keyboard_layout: u32,
    #[serde(default)]
    pub keyboard_type: u32,
    #[serde(default)]
    pub keyboard_subtype: u32,
    #[serde(default)]
    pub keyboard_function_key: u32,
    #[serde(default)]
    pub ime_file_name: String,
    #[serde(default)]
    pub desktop_width: u16,
    #[serde(default)]
    pub desktop_height: u16,
}

pub fn resolve_pipe_name_from_env() -> Option<String> {
    std::env::var(CONTROL_PIPE_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn default_pipe_name() -> String {
    DEFAULT_CONTROL_PIPE_NAME.to_owned()
}

pub fn pipe_path(pipe_name: &str) -> String {
    if pipe_name.starts_with(r"\\.\pipe\") {
        pipe_name.to_owned()
    } else {
        format!(r"\\.\pipe\{pipe_name}")
    }
}

pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let payload_len =
        u32::try_from(payload.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload too large"))?;

    writer.write_all(&payload_len.to_le_bytes())?;
    writer.write_all(payload)
}

pub fn read_frame(reader: &mut impl Read, max_frame_size: usize) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;

    let frame_len_u32 = u32::from_le_bytes(len_buf);
    let frame_len = usize::try_from(frame_len_u32)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame length does not fit in usize"))?;

    if frame_len > max_frame_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame length exceeds maximum",
        ));
    }

    let mut payload = vec![0u8; frame_len];
    reader.read_exact(&mut payload)?;

    Ok(payload)
}

pub async fn read_async_frame(
    reader: &mut (dyn AsyncRead + Unpin + Send),
    max_frame_size: usize,
) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;

    let frame_len_u32 = u32::from_le_bytes(len_buf);
    let frame_len = usize::try_from(frame_len_u32)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame length does not fit in usize"))?;

    if frame_len > max_frame_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame length exceeds maximum",
        ));
    }

    let mut payload = vec![0u8; frame_len];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

pub async fn write_async_frame(
    writer: &mut (dyn AsyncWrite + Unpin + Send),
    payload: &[u8],
    max_frame_size: usize,
) -> io::Result<()> {
    if payload.len() > max_frame_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame length exceeds maximum",
        ));
    }

    let payload_len =
        u32::try_from(payload.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload too large"))?;

    writer.write_all(&payload_len.to_le_bytes()).await?;
    writer.write_all(payload).await
}

/// Writes a message as a JSON frame; the serialized copy, which may hold a password, is wiped afterwards.
pub fn write_json_message<T: Serialize>(writer: &mut impl Write, message: &T) -> io::Result<()> {
    let mut payload = serde_json::to_vec(message).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to serialize message: {error}"),
        )
    })?;

    let result = write_frame(writer, &payload);
    payload.zeroize();
    result
}

/// Reads a JSON frame; the buffer it was read into, which may hold a password, is wiped afterwards.
pub fn read_json_message<T: DeserializeOwned>(reader: &mut impl Read, max_frame_size: usize) -> io::Result<T> {
    let mut payload = read_frame(reader, max_frame_size)?;

    let message = serde_json::from_slice(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("failed to decode message: {error}")));
    payload.zeroize();
    message
}

/// The error a control message with another protocol version, or none, decodes to.
///
/// [`is_protocol_version_mismatch`] recognizes it inside an [`io::Error`].
#[derive(Debug)]
pub struct ProtocolVersionMismatch {
    /// The version the peer sent; `None` for a peer that predates versioning.
    pub peer_version: Option<u32>,
}

impl core::fmt::Display for ProtocolVersionMismatch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.peer_version {
            Some(version) => write!(f, "the peer speaks control protocol version {version}")?,
            None => f.write_str("the peer sent no control protocol version")?,
        }
        write!(
            f,
            ", this build speaks version {CONTROL_PROTOCOL_VERSION}; install the provider and the service from the same build"
        )
    }
}

impl core::error::Error for ProtocolVersionMismatch {}

/// Whether `error` reports a control message with another protocol version.
pub fn is_protocol_version_mismatch(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<ProtocolVersionMismatch>())
}

#[derive(Serialize)]
struct VersionedMessage<'a, T> {
    protocol_version: u32,
    #[serde(flatten)]
    message: &'a T,
}

#[derive(Deserialize)]
struct VersionHeader {
    protocol_version: Option<u32>,
}

/// Serializes a control message with [`CONTROL_PROTOCOL_VERSION`]; the buffer is wiped when dropped.
pub fn encode_control_message<T: Serialize>(message: &T) -> io::Result<Zeroizing<Vec<u8>>> {
    serde_json::to_vec(&VersionedMessage {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        message,
    })
    .map(Zeroizing::new)
    .map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to serialize message: {error}"),
        )
    })
}

/// Decodes a control message, refusing one whose protocol version is not [`CONTROL_PROTOCOL_VERSION`].
///
/// The version is checked first, so a message from a newer peer is refused for its version rather
/// than for a command this build does not know.
pub fn decode_control_message<T: DeserializeOwned>(payload: &[u8]) -> io::Result<T> {
    let header: VersionHeader = serde_json::from_slice(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("failed to decode message: {error}")))?;
    if header.protocol_version != Some(CONTROL_PROTOCOL_VERSION) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            ProtocolVersionMismatch {
                peer_version: header.protocol_version,
            },
        ));
    }

    serde_json::from_slice(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("failed to decode message: {error}")))
}

/// Writes a control message as a frame; see [`encode_control_message`].
pub fn write_control_message<T: Serialize>(writer: &mut impl Write, message: &T) -> io::Result<()> {
    write_frame(writer, &encode_control_message(message)?)
}

/// Reads a control message from a frame; see [`decode_control_message`]. The buffer is wiped afterwards.
pub fn read_control_message<T: DeserializeOwned>(reader: &mut impl Read, max_frame_size: usize) -> io::Result<T> {
    let payload = Zeroizing::new(read_frame(reader, max_frame_size)?);
    decode_control_message(&payload)
}
