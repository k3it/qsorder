//! The logger's UDP port. Other programs may listen on it too, but only one qsorder.

use socket2::{Domain, Socket, Type};
use std::{
    fs::{File, TryLockError},
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
};

/// The open port.
pub struct Port {
    pub sock: UdpSocket,
    /// Held as long as the port is open. `None` if the lock file cannot be used.
    _lock: Option<File>,
}

/// Opens `port` so that other programs can open it too, if they also ask for that. All of them get
/// what is sent to a broadcast address, but only one gets what is sent to 127.0.0.1.
pub fn open(port: u16) -> io::Result<Port> {
    let lock = lock(port)?;
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    sock.set_reuse_address(true)?;
    #[cfg(target_os = "macos")] // there SO_REUSEADDR alone does not share a port
    sock.set_reuse_port(true)?;
    sock.set_broadcast(true)?;
    sock.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    Ok(Port { sock: sock.into(), _lock: lock })
}

/// Fails if another qsorder has `port`: opening a shared port does not tell. The system lets go of
/// the lock when the program ends, however it ends.
/// Not opened to append: Windows does not lock such a file.
fn lock(port: u16) -> io::Result<Option<File>> {
    let file = std::env::temp_dir().join(format!("qsorder-udp-{port}.lock"));
    let locked =
        File::options().read(true).write(true).create(true).truncate(false).open(&file).map(|f| (f.try_lock(), f));
    match locked {
        Ok((Ok(()), f)) => Ok(Some(f)),
        Ok((Err(TryLockError::WouldBlock), _)) => Err(io::ErrorKind::AddrInUse.into()),
        Ok((Err(TryLockError::Error(e)), _)) | Err(e) => {
            log::warn!("{}: {e}", file.display());
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another program that shares the port.
    fn other(port: u16) -> io::Result<UdpSocket> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
        sock.set_reuse_address(true)?;
        #[cfg(target_os = "macos")]
        sock.set_reuse_port(true)?;
        sock.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
        Ok(sock.into())
    }

    fn unused() -> u16 {
        UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn shares_the_port_whoever_comes_first() {
        let port = unused();
        let first = other(port).unwrap();
        let ours = open(port).unwrap();
        drop(first);
        let second = other(port).unwrap();
        drop((ours, second));
    }

    #[test]
    fn only_one_qsorder_has_the_port() {
        let port = unused();
        let ours = open(port).unwrap();
        assert_eq!(open(port).err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        drop(ours);
        open(port).unwrap();
    }

    #[test]
    fn a_program_that_does_not_share_keeps_the_port() {
        let theirs = UdpSocket::bind("0.0.0.0:0").unwrap();
        assert!(open(theirs.local_addr().unwrap().port()).is_err());
    }

    /// Broadcasts within this computer, which not every system passes on.
    #[cfg(target_os = "linux")]
    #[test]
    fn all_programs_get_a_broadcast() {
        let port = unused();
        let (ours, other) = (open(port).unwrap(), other(port).unwrap());
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.set_broadcast(true).unwrap();
        tx.send_to(b"qso", ("127.255.255.255", port)).unwrap();
        for sock in [&ours.sock, &other] {
            sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = [0; 9];
            let n = sock.recv(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"qso");
        }
    }
}
