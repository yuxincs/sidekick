use rustix::process::geteuid;
use std::{fs, io, os::unix::fs::PermissionsExt, path::PathBuf};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

// A short address also works when the profile path exceeds sun_path's limit.
// Bind a fresh random name before publishing it. Never unlink an existing path.
fn socket_path(id: Uuid) -> PathBuf {
    PathBuf::from(format!("/tmp/sidekick-{id}.sock"))
}

pub(super) struct Listener {
    socket: UnixListener,
    path: PathBuf,
}

impl Listener {
    pub(super) fn bind(id: Uuid) -> io::Result<Self> {
        let path = socket_path(id);
        let socket = UnixListener::bind(&path)?;
        let listener = Self { socket, path };
        fs::set_permissions(&listener.path, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        let (stream, _) = self.socket.accept().await?;
        check_peer(&stream, None)?;
        Ok(stream)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn check_peer(stream: &UnixStream, server_pid: Option<u32>) -> io::Result<()> {
    let peer = stream.peer_cred()?;
    if peer.uid() != geteuid().as_raw()
        || server_pid.is_some_and(|pid| peer.pid() != i32::try_from(pid).ok())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unexpected Sidekick peer",
        ));
    }
    Ok(())
}

pub(super) async fn connect(id: Uuid, pid: u32) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket_path(id)).await?;
    check_peer(&stream, Some(pid))?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_socket_rejects_wrong_server_and_cleans_up() {
        let id = Uuid::new_v4();
        let mut listener = Listener::bind(id).unwrap();
        let path = socket_path(id);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(Listener::bind(id).is_err());
        let (client, peer) = tokio::join!(connect(id, std::process::id()), listener.accept());
        client.unwrap();
        peer.unwrap();
        assert_eq!(
            connect(id, 0).await.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(listener);
        assert!(!path.exists());
    }
}
