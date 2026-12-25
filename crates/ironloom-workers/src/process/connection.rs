//! One-shot original-child ownership of a connected loopback TCP peer.
use super::{Identity, identity};
use crate::sandbox::SandboxError;
use std::{
    collections::BTreeSet,
    io::Read,
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::MetadataExt,
};

const MAX_TCP_TABLE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PROCESS_DESCRIPTORS: usize = 16_384;
const ESTABLISHED: &str = "01";

fn address(value: &str) -> Result<SocketAddr, SandboxError> {
    let (ip, port) = value.split_once(':').ok_or(SandboxError)?;
    let ip = u32::from_str_radix(ip, 16).map_err(|_| SandboxError)?;
    let port = u16::from_str_radix(port, 16).map_err(|_| SandboxError)?;
    Ok(SocketAddr::from((Ipv4Addr::from(ip.to_ne_bytes()), port)))
}
fn peer_inode(
    table: &str,
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<Option<u64>, SandboxError> {
    let mut found = None;
    for row in table.lines().skip(1) {
        let fields = row.split_whitespace().collect::<Vec<_>>();
        if fields.len() < 10 {
            return Err(SandboxError);
        }
        // The observed peer has the inverse tuple of the client's retained connection.
        if fields[3] == ESTABLISHED && address(fields[1])? == remote && address(fields[2])? == local
        {
            let inode = fields[9].parse::<u64>().map_err(|_| SandboxError)?;
            // Linux can list one connection twice when the table changes during the read. Rows that
            // name different sockets or owners stay ambiguous.
            let socket = (fields[7], inode);
            if inode != 0 && found.replace(socket).is_some_and(|first| first != socket) {
                return Err(SandboxError);
            }
        }
    }
    Ok(found.map(|(_, inode)| inode))
}
fn owns(expected: &Identity, local: SocketAddr, remote: SocketAddr) -> Result<bool, SandboxError> {
    if identity(expected.pid)? != *expected {
        return Err(SandboxError);
    }
    let own_ns = std::fs::metadata("/proc/self/ns/net").map_err(|_| SandboxError)?;
    let peer_ns =
        std::fs::metadata(format!("/proc/{}/ns/net", expected.pid)).map_err(|_| SandboxError)?;
    if (own_ns.dev(), own_ns.ino()) != (peer_ns.dev(), peer_ns.ino()) {
        return Err(SandboxError);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(format!("/proc/{}/net/tcp", expected.pid))
        .map_err(|_| SandboxError)?
        .take(MAX_TCP_TABLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SandboxError)?;
    if bytes.len() as u64 > MAX_TCP_TABLE_BYTES {
        return Err(SandboxError);
    }
    let inode = peer_inode(
        std::str::from_utf8(&bytes).map_err(|_| SandboxError)?,
        local,
        remote,
    )?;
    let mut sockets = BTreeSet::new();
    for (count, entry) in std::fs::read_dir(format!("/proc/{}/fd", expected.pid))
        .map_err(|_| SandboxError)?
        .enumerate()
    {
        if count >= MAX_PROCESS_DESCRIPTORS {
            return Err(SandboxError);
        }
        let path = entry.map_err(|_| SandboxError)?.path();
        let target = match std::fs::read_link(path) {
            Ok(target) => target,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(SandboxError),
        };
        if let Some(value) = target
            .to_str()
            .and_then(|s| s.strip_prefix("socket:["))
            .and_then(|s| s.strip_suffix(']'))
        {
            sockets.insert(value.parse::<u64>().map_err(|_| SandboxError)?);
        }
    }
    if identity(expected.pid)? != *expected {
        return Err(SandboxError);
    }
    Ok(inode.is_some_and(|inode| sockets.contains(&inode)))
}
/// Verifies the accepted server socket of one already connected IPv4 loopback stream.
/// The original boot/start identity and network namespace must still match. The caller must
/// retain this exact connection. The local connector may first complete its one fixed public
/// HEAD handshake; all protected traffic waits for success. Every reconnect needs a new check.
/// Missing, replaced or inaccessible facts deny use immediately, without polling for acceptance.
pub async fn verify_connection(
    expected: &Identity,
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<(), SandboxError> {
    if !local.is_ipv4()
        || !remote.is_ipv4()
        || !local.ip().is_loopback()
        || !remote.ip().is_loopback()
        || local.port() == 0
        || remote.port() == 0
    {
        return Err(SandboxError);
    }
    if owns(expected, local, remote)? {
        Ok(())
    } else {
        Err(SandboxError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn accepted_peer_requires_original_process_and_start_without_sending_bytes() {
        use tokio::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let local = connection.local_addr().unwrap();
        let remote = connection.peer_addr().unwrap();
        let original = identity(std::process::id()).unwrap();
        // A listening original process is insufficient: its accepted descriptor must exist.
        assert!(verify_connection(&original, local, remote).await.is_err());
        let (peer, _) = listener.accept().await.unwrap();
        verify_connection(&original, local, remote).await.unwrap();
        let mut wrong = original.clone();
        wrong.start = ironloom_core::Counter::new(original.start.get() + 1);
        assert!(verify_connection(&wrong, local, remote).await.is_err());
        let mut wrong_boot = original.clone();
        wrong_boot.boot = ironloom_core::ActorId::new("foreign-boot").unwrap();
        assert!(verify_connection(&wrong_boot, local, remote).await.is_err());
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let foreign = identity(child.id().unwrap()).unwrap();
        assert!(verify_connection(&foreign, local, remote).await.is_err());
        let mut buffer = [0u8; 1];
        assert!(
            matches!(peer.try_read(&mut buffer), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        assert!(child.try_wait().unwrap().is_none());
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    #[test]
    fn exact_inverse_established_tuple_only() {
        let local = "127.0.0.1:40000".parse().unwrap();
        let remote = "127.0.0.1:8080".parse().unwrap();
        let table = "header\n0: 0100007F:1F90 0100007F:9C40 01 0:0 0:0 0 0 0 123\n";
        assert_eq!(peer_inode(table, local, remote).unwrap(), Some(123));
        assert_eq!(peer_inode(table, remote, local).unwrap(), None);
        assert_eq!(
            peer_inode(&table.replace(" 01 ", " 0A "), local, remote).unwrap(),
            None
        );
        assert!(peer_inode("header\nmalformed", local, remote).is_err());
    }

    /// Rows of one port in a table that Linux returned while other connections opened and closed.
    const LISTED_TWICE: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
  14: 0100007F:81E3 00000000:0000 0A 00000000:00000000 00:00000000 00000000   501        0 1793983 1 0000000000000000 100 0 0 10 0                   
 379: 0100007F:C7D2 0100007F:81E3 08 00000000:00000000 02:000005BD 00000000   501        0 1796347 4 0000000000000000 20 4 29 10 -1                  
 738: 0100007F:C7E0 0100007F:81E3 01 00000000:00000000 02:000005DB 00000000   501        0 1796362 3 0000000000000000 20 4 30 10 -1                  
 948: 0100007F:81E3 0100007F:C7D2 04 00000001:00000000 01:00000010 00000000     0        0 0 2 0000000000000000 20 4 31 10 -1                        
1286: 0100007F:81E3 0100007F:C7E0 01 00000000:00000000 00:00000000 00000000   501        0 1796363 2 0000000000000000 20 4 31 10 -1                  
1290: 0100007F:81E3 0100007F:C7E0 01 00000000:00000000 00:00000000 00000000   501        0 1796363 2 0000000000000000 20 4 31 10 -1                  
";

    #[test]
    fn a_connection_listed_twice_is_still_one_connection() {
        let local = "127.0.0.1:51168".parse().unwrap();
        let remote = "127.0.0.1:33251".parse().unwrap();
        assert_eq!(
            peer_inode(LISTED_TWICE, local, remote).unwrap(),
            Some(1796363)
        );
        // Only the last row changes: another socket, then another owner, makes the peer ambiguous.
        let (first, last) = LISTED_TWICE.split_at(LISTED_TWICE.rfind("1290:").unwrap());
        for (value, other) in [("1796363", "1796364"), ("  501 ", "  502 ")] {
            assert!(last.contains(value));
            let changed = format!("{first}{}", last.replace(value, other));
            assert!(peer_inode(&changed, local, remote).is_err(), "{other}");
        }
    }
}
