//! Minimal RFC 1928 no-auth CONNECT only. Reads exact protocol fields, so
//! coalesced application bytes remain in the socket for the relay.
use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

use super::validate_remote;

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
const REPLY_LIMIT: Duration = Duration::from_secs(1);
const REJECT_DRAIN_LIMIT: Duration = Duration::from_millis(250);
const REJECT_DRAIN_BYTES: usize = 512;

pub(super) async fn request(stream: &mut TcpStream) -> Result<(String, u16), ()> {
    // One total deadline across greeting and entire request, not an
    // independent timer for every byte of a slow client.
    let parsed = timeout(HANDSHAKE_LIMIT, parse(stream))
        .await
        .unwrap_or(Err(()));
    if parsed.is_err() {
        close_rejected(stream).await;
    }
    parsed
}

// A peer may have coalesced the rejected request with remaining address/port
// or payload bytes. Half-close the write side after the refusal and consume a
// bounded amount of remaining ingress without interpreting or forwarding it.
// In particular an abortive Windows close can otherwise reset the socket
// before the client receives the RFC1928 failure reply. The original total
// handshake deadline still controls admission; teardown has its own tiny cap.
async fn close_rejected(stream: &mut TcpStream) {
    let _ = timeout(REJECT_DRAIN_LIMIT, async {
        stream.shutdown().await?;
        let mut remaining = REJECT_DRAIN_BYTES;
        let mut scratch = [0u8; 128];
        while remaining != 0 {
            let count = remaining.min(scratch.len());
            let received = stream.read(&mut scratch[..count]).await?;
            if received == 0 {
                break;
            }
            remaining -= received;
        }
        Ok::<(), io::Error>(())
    })
    .await;
}

/// Failure only: preserve an exact protocol reply before bounded teardown.
pub(super) async fn reject_reply(stream: &mut TcpStream, code: u8) {
    if reply(stream, code).await.is_ok() {
        close_rejected(stream).await;
    }
}

async fn parse(stream: &mut TcpStream) -> Result<(String, u16), ()> {
    let mut greeting = [0; 2];
    stream.read_exact(&mut greeting).await.map_err(|_| ())?;
    if greeting[0] != 5 {
        return Err(());
    }
    let mut methods = [0; 255];
    let count = usize::from(greeting[1]);
    stream
        .read_exact(&mut methods[..count])
        .await
        .map_err(|_| ())?;
    if !methods[..count].contains(&0) {
        stream.write_all(&[5, 0xff]).await.map_err(|_| ())?;
        return Err(());
    }
    stream.write_all(&[5, 0]).await.map_err(|_| ())?;
    let mut header = [0; 4];
    stream.read_exact(&mut header).await.map_err(|_| ())?;
    if header[0] != 5 || header[2] != 0 {
        return refuse(stream, 1).await;
    }
    // Only CONNECT is supported; no BIND or UDP ASSOCIATE.
    if header[1] != 1 {
        return refuse(stream, 7).await;
    }
    let host = match header[3] {
        1 => {
            let mut octets = [0; 4];
            stream.read_exact(&mut octets).await.map_err(|_| ())?;
            Ipv4Addr::from(octets).to_string()
        }
        4 => {
            let mut octets = [0; 16];
            stream.read_exact(&mut octets).await.map_err(|_| ())?;
            Ipv6Addr::from(octets).to_string()
        }
        3 => {
            let count = usize::from(stream.read_u8().await.map_err(|_| ())?);
            if count == 0 {
                return refuse(stream, 1).await;
            }
            let mut domain = [0; 255];
            stream
                .read_exact(&mut domain[..count])
                .await
                .map_err(|_| ())?;
            let Ok(host) = std::str::from_utf8(&domain[..count]) else {
                return refuse(stream, 1).await;
            };
            // Address type DOMAINNAME cannot smuggle bracketed addresses or
            // colon-delimited host:port. Literal IPv6 has its own wire type.
            if host.contains([':', '[', ']']) {
                return refuse(stream, 1).await;
            }
            host.to_owned()
        }
        _ => return refuse(stream, 8).await,
    };
    let port = stream.read_u16().await.map_err(|_| ())?;
    if validate_remote(&host, port).is_err() {
        return refuse(stream, 1).await;
    }
    Ok((host, port))
}

async fn refuse(stream: &mut TcpStream, code: u8) -> Result<(String, u16), ()> {
    let _ = reply(stream, code).await;
    Err(())
}

/// SSH direct-tcpip does not report its remote outbound socket's bind
/// address/port. BND.ADDR=0.0.0.0, BND.PORT=0 communicates unavailable
/// endpoint instead of fabricating a local or remote socket address.
pub(super) async fn reply(stream: &mut TcpStream, code: u8) -> io::Result<()> {
    timeout(
        REPLY_LIMIT,
        stream.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SOCKS reply timed out"))?
}
