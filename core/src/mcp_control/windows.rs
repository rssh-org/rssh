use std::io;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

use super::{validate_instance, BoxStream, LocalListener, LocalTransport};
use crate::mcp_control::{read_descriptor, ControlDescriptor};

pub(super) static TRANSPORT: WindowsTransport = WindowsTransport;
pub(super) struct WindowsTransport;
const PREFIX: &str = r"\\.\pipe\rssh-mcp-";
const ERROR_PIPE_BUSY: i32 = 231;

fn validate_path(endpoint: &str) -> io::Result<()> {
    let instance_id = endpoint
        .strip_prefix(PREFIX)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid MCP pipe name"))?;
    TRANSPORT.validate_endpoint(endpoint, instance_id)
}

fn create_server(endpoint: &str, first: bool) -> io::Result<NamedPipeServer> {
    ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .create(endpoint)
}

#[async_trait]
impl LocalTransport for WindowsTransport {
    async fn bind(&self, endpoint: &str) -> io::Result<Box<dyn LocalListener>> {
        validate_path(endpoint)?;
        Ok(Box::new(PipeListener {
            server: create_server(endpoint, true)?,
            endpoint: endpoint.into(),
        }))
    }

    async fn connect(&self, endpoint: &str) -> io::Result<BoxStream> {
        validate_path(endpoint)?;
        loop {
            // Preserve ClientOptions' SECURITY_IDENTIFICATION default: opening
            // another process's pipe must not grant it client impersonation.
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(Box::new(client)),
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    // request() bounds this retry loop with its connect timeout.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn endpoint(&self, instance_id: &str) -> io::Result<String> {
        validate_instance(instance_id)?;
        Ok(format!("{PREFIX}{instance_id}"))
    }

    fn validate_endpoint(&self, endpoint: &str, instance_id: &str) -> io::Result<()> {
        if endpoint != self.endpoint(instance_id)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MCP pipe does not match its instance",
            ));
        }
        Ok(())
    }
}

pub(in crate::mcp_control) fn remove_stale(
    path: &std::path::Path,
    descriptor: &ControlDescriptor,
) -> io::Result<()> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_INVALID_PARAMETER: i32 = 87;

    // An existing, reused or inaccessible process is not proof of abandonment.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, descriptor.pid) };
    if !handle.is_null() {
        drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        return Ok(());
    }
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER) {
        return Ok(());
    }
    // Windows destroys pipes on exit. A busy or inaccessible pipe must stay.
    if matches!(ClientOptions::new().open(&descriptor.endpoint), Err(error) if error.kind() == io::ErrorKind::NotFound)
        && std::fs::symlink_metadata(path)?.is_file()
        && read_descriptor(path).is_ok_and(|current| current == *descriptor)
    {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

struct PipeListener {
    server: NamedPipeServer,
    endpoint: String,
}

#[async_trait]
impl LocalListener for PipeListener {
    async fn accept(&mut self) -> io::Result<BoxStream> {
        self.server.connect().await?;
        // Keep at least one server instance alive between accepted clients.
        // The first-instance guard applies only to bind, not this replacement.
        // No await between creating the successor and handing off the client.
        let successor = create_server(&self.endpoint, false)?;
        let connected = std::mem::replace(&mut self.server, successor);
        Ok(Box::new(connected))
    }
}
