//! Remote-control Unix domain socket IPC server and client (`astraterm msg`).
//!
//! Uses a bounded 4-byte big-endian length prefix followed by UTF-8 TOML payloads
//! over a user-private Unix socket (`0o700` parent directory, `0o600` socket).

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Hard ceiling for one IPC frame (64 KiB).
pub const MAX_IPC_FRAME_BYTES: usize = 64 * 1024;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Command sent from `astraterm msg` to a running AstraTerm instance.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum IpcRequest {
    NewTab {
        cwd: Option<PathBuf>,
        profile: Option<String>,
        title: Option<String>,
        command: Vec<String>,
    },
    Split {
        vertical: bool,
        cwd: Option<PathBuf>,
        command: Vec<String>,
    },
    NewWindow {
        profile: Option<String>,
    },
    SendText {
        text: String,
        enter: bool,
    },
    SetTheme {
        name: String,
    },
    ToggleFloating,
    RenameTab {
        title: String,
    },
    ReloadConfig,
    WorkspaceSave {
        name: String,
    },
    WorkspaceSwitch {
        name: String,
    },
    WorkspaceList,
    WorkspaceDelete {
        name: String,
    },
    Status,
}

/// Answer returned by the running AstraTerm instance.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcResponse {
    pub ok: bool,
    pub message: String,
}

impl IpcResponse {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
        }
    }
}

/// Wrapper struct so enum variants always serialize as valid TOML tables.
#[derive(Debug, Serialize, Deserialize)]
struct FrameEnvelope<T> {
    payload: T,
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<(), String> {
    let encoded = toml::to_string(&FrameEnvelope { payload: value })
        .map_err(|error| format!("could not encode IPC frame: {error}"))?;
    let bytes = encoded.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "IPC payload size {} is outside 1..={MAX_IPC_FRAME_BYTES}",
            bytes.len()
        ));
    }
    let len = (bytes.len() as u32).to_be_bytes();
    writer
        .write_all(&len)
        .and_then(|_| writer.write_all(bytes))
        .and_then(|_| writer.flush())
        .map_err(|error| format!("could not write IPC frame: {error}"))
}

pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> Result<T, String> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .map_err(|error| format!("could not read IPC frame length: {error}"))?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "IPC frame length {len} exceeds 1..={MAX_IPC_FRAME_BYTES}"
        ));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|error| format!("could not read IPC frame body: {error}"))?;
    let text =
        String::from_utf8(buf).map_err(|error| format!("IPC frame is not UTF-8: {error}"))?;
    let envelope: FrameEnvelope<T> =
        toml::from_str(&text).map_err(|error| format!("could not decode IPC frame: {error}"))?;
    Ok(envelope.payload)
}

/// Background Unix socket listener owned by the running GUI process.
pub struct IpcServer {
    socket_path: PathBuf,
    owns_socket: bool,
}

impl IpcServer {
    /// Starts listening at `socket_path`, returning `Ok(None)` if another live instance
    /// already owns the socket.
    pub fn start<F>(socket_path: PathBuf, handler: F) -> std::io::Result<Option<Self>>
    where
        F: Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
    {
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }

        if socket_path.exists() {
            if UnixStream::connect(&socket_path).is_ok() {
                // Another live instance already owns this socket; leave it untouched.
                return Ok(None);
            }
            let _ = std::fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path)?;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));

        let path_for_thread = socket_path.clone();
        std::thread::Builder::new()
            .name("astraterm-ipc".to_owned())
            .spawn(move || {
                tracing::debug!(socket = %path_for_thread.display(), "IPC listener started");
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                    let response = match read_frame::<_, IpcRequest>(&mut stream) {
                        Ok(request) => handler(request),
                        Err(error) => IpcResponse::err(error),
                    };
                    let _ = write_frame(&mut stream, &response);
                }
            })?;

        Ok(Some(Self {
            socket_path,
            owns_socket: true,
        }))
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        if self.owns_socket {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

/// Sends a single [`IpcRequest`] to a running AstraTerm socket and returns its [`IpcResponse`].
pub fn send_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse, String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|error| {
        format!(
            "could not connect to AstraTerm socket `{}`: {error}",
            socket_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    write_frame(&mut stream, request)?;
    read_frame(&mut stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trips_all_request_variants() {
        let requests = [
            IpcRequest::NewTab {
                cwd: Some(PathBuf::from("/tmp")),
                profile: Some("work".to_owned()),
                title: Some("api".to_owned()),
                command: vec!["nvim".to_owned(), "README.md".to_owned()],
            },
            IpcRequest::Split {
                vertical: true,
                cwd: None,
                command: Vec::new(),
            },
            IpcRequest::NewWindow { profile: None },
            IpcRequest::SendText {
                text: "echo hi".to_owned(),
                enter: true,
            },
            IpcRequest::SetTheme {
                name: "dawn".to_owned(),
            },
            IpcRequest::ToggleFloating,
            IpcRequest::RenameTab {
                title: "logs".to_owned(),
            },
            IpcRequest::ReloadConfig,
            IpcRequest::WorkspaceSave {
                name: "dev".to_owned(),
            },
            IpcRequest::WorkspaceSwitch {
                name: "dev".to_owned(),
            },
            IpcRequest::WorkspaceList,
            IpcRequest::WorkspaceDelete {
                name: "dev".to_owned(),
            },
            IpcRequest::Status,
        ];

        for req in requests {
            let mut buf = Vec::new();
            write_frame(&mut buf, &req).unwrap();
            let mut cursor = Cursor::new(buf);
            let decoded: IpcRequest = read_frame(&mut cursor).unwrap();
            assert_eq!(decoded, req);
        }
    }

    #[test]
    fn rejects_empty_or_oversized_frames() {
        let zero = 0u32.to_be_bytes();
        assert!(read_frame::<_, IpcResponse>(&mut Cursor::new(zero)).is_err());

        let huge = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_be_bytes();
        assert!(read_frame::<_, IpcResponse>(&mut Cursor::new(huge)).is_err());
    }

    #[test]
    fn unix_socket_server_handles_client_and_recovers_stale_socket() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("astraterm-ipc-test-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ipc.sock");
        // Pre-create a stale non-listening file to confirm recovery.
        std::fs::write(&sock, "stale").unwrap();

        let server = IpcServer::start(sock.clone(), |req| match req {
            IpcRequest::Status => IpcResponse::ok("alive"),
            IpcRequest::SetTheme { name } => IpcResponse::ok(format!("theme:{name}")),
            _ => IpcResponse::err("unexpected"),
        })
        .unwrap()
        .expect("server must claim stale socket");

        let resp = send_request(&sock, &IpcRequest::Status).unwrap();
        assert_eq!(resp, IpcResponse::ok("alive"));

        let resp2 = send_request(
            &sock,
            &IpcRequest::SetTheme {
                name: "dawn".to_owned(),
            },
        )
        .unwrap();
        assert_eq!(resp2, IpcResponse::ok("theme:dawn"));

        drop(server);
        assert!(!sock.exists(), "socket is removed when IpcServer drops");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
