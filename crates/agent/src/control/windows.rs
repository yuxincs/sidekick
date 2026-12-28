use std::{
    ffi::{CStr, CString},
    io, mem,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    time::Duration,
};

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_BUSY, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidA, ConvertStringSecurityDescriptorToSecurityDescriptorA,
            SDDL_REVISION_1,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    },
    Storage::FileSystem::SECURITY_ANONYMOUS,
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn pipe_name(id: Uuid) -> String {
    format!(r"\\.\pipe\sidekick-{id}")
}

pub(super) struct Listener {
    name: String,
    acl: CString,
    next: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind(id: Uuid) -> io::Result<Self> {
        let name = pipe_name(id);
        let acl = owner_acl()?;
        let next = instance(&name, &acl, true)?;
        Ok(Self { name, acl, next })
    }

    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let connected = self.next.connect().await;
        // Keep the name occupied even if a client disconnects during accept.
        let next = instance(&self.name, &self.acl, false)?;
        let current = mem::replace(&mut self.next, next);
        connected.map(|()| current)
    }
}

fn owner_acl() -> io::Result<CString> {
    let user = current_user_sid()?;
    // Set the owner explicitly (the token's default can be a group).
    // The protected DACL grants only this account read/write access.
    Ok(CString::new(format!("O:{user}D:P(A;;GRGW;;;{user})"))?)
}

#[expect(unsafe_code, reason = "Read the agent's Windows account SID")]
pub(crate) fn current_user_sid() -> io::Result<String> {
    #[repr(C)]
    struct UserBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut buffer = UserBuffer {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut token = ptr::null_mut();
    let mut length = 0;
    let mut sid = ptr::null_mut();
    // SAFETY: OpenProcessToken writes one owned handle on success. The aligned
    // buffer holds TOKEN_USER and its trailing SID, and stays in place until
    // ConvertSidToStringSidA copies that SID into a LocalFree-owned C string.
    let user = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            (&raw mut buffer).cast(),
            size_of::<UserBuffer>() as u32,
            &mut length,
        ) == 0
            || ConvertSidToStringSidA(buffer.user.User.Sid, &mut sid) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = CStr::from_ptr(sid.cast()).to_string_lossy().into_owned();
        LocalFree(sid.cast());
        user
    };
    Ok(user)
}

#[expect(
    unsafe_code,
    reason = "Supply a private security descriptor to CreateNamedPipeW"
)]
fn instance(name: &str, acl: &CStr, first: bool) -> io::Result<NamedPipeServer> {
    let mut descriptor = ptr::null_mut();
    // SAFETY: The SDDL is NUL-terminated. On success, both the descriptor
    // and attributes stay live through synchronous pipe creation. Windows
    // copies the descriptor and we free the original exactly once.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorA(
            acl.as_ptr().cast(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attributes).cast());
        LocalFree(descriptor);
        result
    }
}

#[expect(
    unsafe_code,
    reason = "Verify the connected Windows named pipe's server PID"
)]
pub(super) async fn connect(id: Uuid, pid: u32) -> io::Result<NamedPipeClient> {
    let name = pipe_name(id);
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_ANONYMOUS);
    let mut retries = 20;
    let client = loop {
        match options.open(&name) {
            Ok(pipe) => break pipe,
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && retries > 0 => {
                retries -= 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    };
    let mut actual = 0;
    // SAFETY: The client owns the pipe handle throughout the call and actual
    // is writable for the single process ID. No request has been sent yet.
    if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut actual) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if actual != pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Sidekick control pipe belongs to a different process",
        ));
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn same_user_can_connect_repeatedly_and_name_stays_reserved() {
        let id = Uuid::new_v4();
        let mut listener = Listener::bind(id).unwrap();
        for _ in 0..2 {
            assert!(Listener::bind(id).is_err());
            let (server, client) = tokio::join!(listener.accept(), connect(id, std::process::id()));
            let (mut server, mut client) = (server.unwrap(), client.unwrap());
            client.write_u8(42).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), 42);
            server.write_u8(7).await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), 7);
        }
    }

    #[tokio::test]
    async fn retries_while_another_client_occupies_the_pending_instance() {
        let id = Uuid::new_v4();
        let mut listener = Listener::bind(id).unwrap();
        let _first = connect(id, std::process::id()).await.unwrap();
        // Try the second client before accept can create another instance.
        let (second, first) = tokio::join!(
            biased;
            connect(id, std::process::id()),
            listener.accept()
        );
        first.unwrap();
        second.unwrap();
    }

    #[tokio::test]
    async fn rejects_unexpected_server_before_returning_the_client() {
        let id = Uuid::new_v4();
        let _listener = Listener::bind(id).unwrap();
        let error = connect(id, !std::process::id()).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
