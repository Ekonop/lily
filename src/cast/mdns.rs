//! mDNS browser for Cast receivers: queries go out from ephemeral ports, and a
//! shared 5353 listener catches announcements when Windows lets us bind it.

use std::{
    collections::{HashMap, HashSet},
    future::poll_fn,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    os::windows::io::AsRawSocket,
    task::Poll,
    time::{Duration, Instant},
};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::UdpSocket;
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
            IP_ADAPTER_NO_MULTICAST,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{
        AF_INET, SIO_UDP_CONNRESET, SOCKADDR_IN, SOCKET, WSAEMSGSIZE, WSAENETDOWN, WSAENETRESET,
        WSAIoctl,
    },
};

use crate::api::sort_key;

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const SERVICE_TYPE: &str = "_googlecast._tcp.local";
const SERVICE_SUFFIX: &str = "._googlecast._tcp.local";

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;

const CLASS_IN: u16 = 1;
/// QU bit: our ephemeral source port already makes this a legacy query that
/// responders answer by unicast, and the bit says the same to any that check it.
const CLASS_QU: u16 = 0x8001;
const MAX_POINTER_HOPS: usize = 16;
const MAX_DNS_NAME_LEN: usize = 255;

/// Queries go out at 0 s, 1 s, 2 s, 4 s, then every 8 s.
const QUERY_CADENCE_SECS: [u64; 4] = [1, 1, 2, 8];
/// Minimum interval between expiry sweeps inside `DiscoveryCache::apply_at`.
const PRUNE_INTERVAL: Duration = Duration::from_secs(5);
/// Matches the steady query cadence so a silent name is asked about at most that often.
const FOLLOWUP_COOLDOWN: Duration = Duration::from_secs(8);
/// Stays under a typical MTU, well inside RFC 6762's 9000-byte cap.
const MAX_QUERY_BYTES: usize = 1400;
const ERROR_BACKOFF: Duration = Duration::from_millis(50);
const MAX_TRANSIENT_ERRORS: u32 = 16;
const MAX_SERVICES: usize = 128;
const MAX_HOSTS: usize = 256;
const MAX_ASKED: usize = 128;
const MAX_TTL_SECS: u32 = 600;
/// Legacy replies carry TTLs of about 10 s, so one lost reply would otherwise blank a device until the next query.
const TTL_GRACE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastDevice {
    pub id: String,
    pub name: String,
    /// The TXT `md`, left out when it only repeats the name.
    pub model: Option<String>,
    pub addr: IpAddr,
    pub port: u16,
}

/// Only LAN addresses, so a forged record can't point a cast at the internet.
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            (head & 0xfe00) == 0xfc00 || (head & 0xffc0) == 0xfe80
        }
    }
}

/// Browses until the returned handle is aborted, which closes every socket.
pub fn browse(on_change: impl Fn(Vec<CastDevice>) + Send + 'static) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        run_browser(on_change).await;
    })
    .abort_handle()
}

struct BrowserSocket {
    sock: UdpSocket,
    errors: u32,
}

impl BrowserSocket {
    fn new(sock: UdpSocket) -> Self {
        Self { sock, errors: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorAction {
    Continue,
    Backoff,
}

struct SocketSet {
    sockets: Vec<BrowserSocket>,
    qu_count: usize,
    cursor: usize,
    consecutive_errors: u32,
}

impl SocketSet {
    fn new(qu: Vec<UdpSocket>, mcast: Option<UdpSocket>) -> Self {
        let mut sockets: Vec<BrowserSocket> = qu.into_iter().map(BrowserSocket::new).collect();
        let qu_count = sockets.len();
        if let Some(sock) = mcast {
            sockets.push(BrowserSocket::new(sock));
        }
        Self {
            sockets,
            qu_count,
            cursor: 0,
            consecutive_errors: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.sockets.is_empty()
    }

    fn qu_sockets(&self) -> &[BrowserSocket] {
        &self.sockets[..self.qu_count]
    }

    fn on_packet(&mut self, index: usize) {
        self.sockets[index].errors = 0;
        self.consecutive_errors = 0;
    }

    fn on_error(&mut self, index: usize, err: &std::io::Error) -> ErrorAction {
        // an oversized datagram is consumed and dropped; it says nothing about the socket
        if err.raw_os_error() == Some(WSAEMSGSIZE) {
            return ErrorAction::Continue;
        }
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        let evict = if is_transient_udp_error(err) {
            let errors = &mut self.sockets[index].errors;
            *errors = errors.saturating_add(1);
            if *errors == 1 {
                log::debug!("mDNS transient recv error: {err}");
            }
            *errors >= MAX_TRANSIENT_ERRORS
        } else {
            log::debug!("mDNS evicting broken socket: {err}");
            true
        };
        if evict {
            self.sockets.remove(index);
            if index < self.qu_count {
                self.qu_count -= 1;
            }
            self.cursor = self.cursor.checked_rem(self.sockets.len()).unwrap_or(0);
        }
        if self.consecutive_errors >= 2 || evict {
            ErrorAction::Backoff
        } else {
            ErrorAction::Continue
        }
    }

    // stays pending with no sockets, leaving the query tick to reopen them
    async fn recv_any(&mut self, buf: &mut [u8]) -> RecvEvent {
        let count = self.sockets.len();
        poll_fn(|cx| {
            for offset in 0..count {
                let idx = (self.cursor + offset) % count;
                let mut read = tokio::io::ReadBuf::new(buf);
                match self.sockets[idx].sock.poll_recv_from(cx, &mut read) {
                    Poll::Ready(Ok(src)) => {
                        self.cursor = (idx + 1) % count;
                        return Poll::Ready(RecvEvent::Packet {
                            index: idx,
                            len: read.filled().len(),
                            src,
                        });
                    }
                    Poll::Ready(Err(err)) => {
                        self.cursor = (idx + 1) % count;
                        return Poll::Ready(RecvEvent::Error { index: idx, err });
                    }
                    Poll::Pending => {}
                }
            }
            Poll::Pending
        })
        .await
    }
}

enum RecvEvent {
    Packet {
        index: usize,
        len: usize,
        src: SocketAddr,
    },
    Error {
        index: usize,
        err: std::io::Error,
    },
}

fn is_transient_udp_error(err: &std::io::Error) -> bool {
    if matches!(err.raw_os_error(), Some(WSAENETDOWN | WSAENETRESET)) {
        return false;
    }
    matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::ConnectionReset
    )
}

// RFC 6762 drops responses not sent from 5353; the address check keeps off-LAN senders out
fn is_mdns_source(src: SocketAddr) -> bool {
    src.port() == MDNS_PORT && is_local_ip(src.ip())
}

fn emit_if_changed(
    cache: &DiscoveryCache,
    last_emitted: &mut Vec<CastDevice>,
    on_change: &impl Fn(Vec<CastDevice>),
) {
    let next = cache.snapshot();
    if next != *last_emitted {
        last_emitted.clone_from(&next);
        on_change(next);
    }
}

// throttles follow-ups and keeps each query packet small, so chatty peers can't grow the map or our traffic
fn filter_followups<'a>(
    asked: &mut HashMap<(String, u16), Instant>,
    followups: &'a [(String, u16)],
    now: Instant,
) -> Vec<(&'a str, u16)> {
    asked.retain(|_, t| now.saturating_duration_since(*t) < FOLLOWUP_COOLDOWN);
    let mut to_ask = Vec::new();
    let mut bytes = 12;
    for (name, qtype) in followups {
        let key = (name.to_ascii_lowercase(), *qtype);
        if asked.contains_key(&key) {
            continue;
        }
        // wire name is the dotted name plus two length bytes, then type and class
        let size = name.trim_end_matches('.').len() + 6;
        if asked.len() >= MAX_ASKED || bytes + size > MAX_QUERY_BYTES {
            break;
        }
        bytes += size;
        asked.insert(key, now);
        to_ask.push((name.as_str(), *qtype));
    }
    to_ask
}

fn open_browser_sockets() -> (Vec<std::net::UdpSocket>, Option<std::net::UdpSocket>) {
    let ifaces = local_ipv4_interfaces();
    let mut qu_sockets = Vec::new();
    for &iface in &ifaces {
        if let Some(sock) = open_qu_socket(iface) {
            qu_sockets.push(sock);
        }
    }
    if qu_sockets.is_empty()
        && let Some(sock) = open_qu_socket(Ipv4Addr::UNSPECIFIED)
    {
        qu_sockets.push(sock);
    }
    let mcast = open_multicast_listener(&ifaces);
    (qu_sockets, mcast)
}

async fn open_socket_set() -> SocketSet {
    let (raw_qu, raw_mcast) = tokio::task::spawn_blocking(open_browser_sockets)
        .await
        .unwrap_or_default();
    let qu = raw_qu
        .into_iter()
        .filter_map(|s| UdpSocket::from_std(s).ok())
        .collect();
    let mcast = raw_mcast.and_then(|s| UdpSocket::from_std(s).ok());
    let sockets = SocketSet::new(qu, mcast);
    if sockets.is_empty() {
        log::debug!("mDNS browse could not open any UDP socket");
    }
    sockets
}

async fn run_browser(on_change: impl Fn(Vec<CastDevice>) + Send + 'static) {
    let mut sockets = open_socket_set().await;
    let mdns_target = SocketAddrV4::new(MDNS_ADDR, MDNS_PORT);
    let ptr_query = build_query(&[(SERVICE_TYPE, TYPE_PTR)]);
    send_on_all(sockets.qu_sockets(), &ptr_query, mdns_target).await;

    let mut cache = DiscoveryCache::default();
    let mut last_emitted: Vec<CastDevice> = Vec::new();
    let mut asked: HashMap<(String, u16), Instant> = HashMap::new();
    let mut buf = vec![0u8; 9000];
    let mut step = 0usize;
    let sleep = tokio::time::sleep(Duration::from_secs(QUERY_CADENCE_SECS[0]));
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            () = &mut sleep => {
                // the tick's cadence is the reopen backoff after a network change took the asking sockets
                if sockets.qu_sockets().is_empty() {
                    sockets = open_socket_set().await;
                }
                if cache.prune_expired(Instant::now()) {
                    emit_if_changed(&cache, &mut last_emitted, &on_change);
                }
                send_on_all(sockets.qu_sockets(), &ptr_query, mdns_target).await;
                step = (step + 1).min(QUERY_CADENCE_SECS.len() - 1);
                let next = tokio::time::Instant::now() + Duration::from_secs(QUERY_CADENCE_SECS[step]);
                sleep.as_mut().reset(next);
            }
            event = sockets.recv_any(&mut buf) => {
                let len = match event {
                    RecvEvent::Packet { index, len, src } => {
                        sockets.on_packet(index);
                        if !is_mdns_source(src) {
                            continue;
                        }
                        len
                    }
                    RecvEvent::Error { index, err } => {
                        if sockets.on_error(index, &err) == ErrorAction::Backoff {
                            tokio::time::sleep(ERROR_BACKOFF).await;
                        }
                        continue;
                    }
                };
                if len == 0 {
                    continue;
                }
                let records = parse_packet(&buf[..len]);
                if records.is_empty() {
                    continue;
                }
                let (followups, changed) = cache.apply(&records);
                if !followups.is_empty() && !sockets.qu_sockets().is_empty() {
                    let query = {
                        let to_ask = filter_followups(&mut asked, &followups, Instant::now());
                        build_query(&to_ask)
                    };
                    send_on_all(sockets.qu_sockets(), &query, mdns_target).await;
                }
                if changed {
                    emit_if_changed(&cache, &mut last_emitted, &on_change);
                }
            }
        }
    }
}

async fn send_on_all(sockets: &[BrowserSocket], packet: &[u8], target: SocketAddrV4) {
    if packet.is_empty() {
        return;
    }
    for entry in sockets {
        if let Err(e) = entry.sock.send_to(packet, target).await {
            log::debug!("mDNS query send failed: {e}");
        }
    }
}

/// Otherwise an ICMP port-unreachable surfaces as a recv error on an unconnected UDP socket.
fn disable_udp_connreset(sock: &Socket) -> bool {
    let enabled: i32 = 0;
    let mut returned: u32 = 0;
    // SAFETY: `sock` holds a live WinSock handle and `enabled` stays alive for the synchronous ioctl.
    let ret = unsafe {
        WSAIoctl(
            sock.as_raw_socket() as SOCKET,
            SIO_UDP_CONNRESET,
            (&raw const enabled).cast(),
            size_of::<i32>() as u32,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    ret == 0
}

fn open_qu_socket(iface: Ipv4Addr) -> Option<std::net::UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    if !disable_udp_connreset(&sock) {
        log::debug!("mDNS SIO_UDP_CONNRESET failed on QU socket");
    }
    sock.set_nonblocking(true).ok()?;
    sock.bind(&SockAddr::from(SocketAddrV4::new(iface, 0)))
        .ok()?;
    if !iface.is_unspecified() {
        let _ = sock.set_multicast_if_v4(&iface);
    }
    let _ = sock.set_multicast_ttl_v4(255);
    Some(sock.into())
}

fn open_multicast_listener(ifaces: &[Ipv4Addr]) -> Option<std::net::UdpSocket> {
    let sock = match Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) {
        Ok(s) => s,
        Err(e) => {
            log::debug!("mDNS multicast socket failed: {e}");
            return None;
        }
    };
    if !disable_udp_connreset(&sock) {
        log::debug!("mDNS SIO_UDP_CONNRESET failed on multicast socket");
    }
    if let Err(e) = sock.set_reuse_address(true) {
        log::debug!("mDNS SO_REUSEADDR failed: {e}");
        return None;
    }
    if let Err(e) = sock.set_nonblocking(true) {
        log::debug!("mDNS nonblocking failed: {e}");
        return None;
    }
    if let Err(e) = sock.bind(&SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        MDNS_PORT,
    ))) {
        log::debug!("mDNS port 5353 bind unavailable: {e}");
        return None;
    }
    let mut joined = false;
    if ifaces.is_empty() {
        joined = sock
            .join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED)
            .is_ok();
    } else {
        for iface in ifaces {
            if sock.join_multicast_v4(&MDNS_ADDR, iface).is_ok() {
                joined = true;
            }
        }
    }
    if !joined {
        log::debug!("mDNS multicast join failed on all interfaces");
        return None;
    }
    Some(sock.into())
}

/// One query socket per interface, since a socket on the default route never reaches other LANs.
fn local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    const { assert!(align_of::<IP_ADAPTER_ADDRESSES_LH>() <= align_of::<u64>()) };
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut len = 16 * 1024u32;
    let mut buf: Vec<u64> = Vec::new();
    let mut ips = Vec::new();
    for _ in 0..3 {
        buf.resize((len as usize).div_ceil(size_of::<u64>()), 0);
        let Ok(mut size) = u32::try_from(buf.len() * size_of::<u64>()) else {
            break;
        };
        // SAFETY: `buf` is 8-byte aligned (const-asserted) and `size` bytes long, and outlives the walk. Only on
        // ERROR_SUCCESS do the list pointers point into `buf`; sockaddrs are length-checked and read unaligned.
        let status = unsafe {
            let ret = GetAdaptersAddresses(
                u32::from(AF_INET),
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            );
            if ret == ERROR_SUCCESS {
                let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
                while !cur.is_null() {
                    let adapter = &*cur;
                    let up = adapter.OperStatus == IfOperStatusUp;
                    let loopback = adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK;
                    let no_mcast = (adapter.Anonymous2.Flags & IP_ADAPTER_NO_MULTICAST) != 0;
                    if up && !loopback && !no_mcast {
                        let mut uni = adapter.FirstUnicastAddress;
                        while !uni.is_null() {
                            let entry = &*uni;
                            let sa = entry.Address.lpSockaddr;
                            if !sa.is_null()
                                && entry.Address.iSockaddrLength >= size_of::<SOCKADDR_IN>() as i32
                                && (*sa).sa_family == AF_INET
                            {
                                let sin = std::ptr::read_unaligned(sa.cast::<SOCKADDR_IN>());
                                let b = sin.sin_addr.S_un.S_un_b;
                                let ip = Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4);
                                if !ip.is_loopback() && !ip.is_unspecified() && !ips.contains(&ip) {
                                    ips.push(ip);
                                }
                            }
                            uni = entry.Next;
                        }
                    }
                    cur = adapter.Next;
                }
            }
            ret
        };
        if status == ERROR_BUFFER_OVERFLOW && size > 0 {
            len = size;
            continue;
        }
        break;
    }
    ips
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DnsRecord {
    name: String,
    ttl: u32,
    data: RecordData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordData {
    Ptr(String),
    Srv {
        port: u16,
        target: String,
    },
    Txt {
        id: Option<String>,
        name: Option<String>,
        model: Option<String>,
    },
    Addr(IpAddr),
}

fn build_query(questions: &[(&str, u16)]) -> Vec<u8> {
    let mut out = vec![0u8; 12];
    let mut count = 0u16;
    for &(name, qtype) in questions {
        let start = out.len();
        if !encode_name(name, &mut out) {
            out.truncate(start);
            continue;
        }
        out.extend_from_slice(&qtype.to_be_bytes());
        out.extend_from_slice(&CLASS_QU.to_be_bytes());
        count = count.saturating_add(1);
    }
    if count == 0 {
        return Vec::new();
    }
    out[4..6].copy_from_slice(&count.to_be_bytes());
    out
}

fn encode_name(name: &str, out: &mut Vec<u8>) -> bool {
    let trimmed = name.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > MAX_DNS_NAME_LEN {
        return false;
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    true
}

fn read_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut pos = start;
    let mut after_first_jump = None;
    let mut hops = 0usize;
    loop {
        let len = *packet.get(pos)?;
        if len == 0 {
            let next = after_first_jump.unwrap_or(pos + 1);
            return Some((name, next));
        }
        match len & 0xc0 {
            0xc0 => {
                let lo = *packet.get(pos + 1)?;
                let target = (usize::from(len & 0x3f) << 8) | usize::from(lo);
                if target >= packet.len() {
                    return None;
                }
                hops += 1;
                if hops > MAX_POINTER_HOPS {
                    return None;
                }
                if after_first_jump.is_none() {
                    after_first_jump = Some(pos + 2);
                }
                pos = target;
            }
            0x00 => {
                let label_start = pos + 1;
                let label_end = label_start.checked_add(usize::from(len))?;
                let label = packet.get(label_start..label_end)?;
                let decoded = String::from_utf8_lossy(label);
                let sep = usize::from(!name.is_empty());
                if name.len() + sep + decoded.len() > MAX_DNS_NAME_LEN {
                    return None;
                }
                if sep == 1 {
                    name.push('.');
                }
                name.push_str(&decoded);
                pos = label_end;
            }
            _ => return None,
        }
    }
}

/// Advances past a wire DNS name without allocating a `String`.
fn skip_name(packet: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    let mut bytes = 0usize;
    loop {
        let len = *packet.get(pos)?;
        if len == 0 {
            return Some(pos + 1);
        }
        match len & 0xc0 {
            0xc0 => {
                let lo = *packet.get(pos + 1)?;
                let target = (usize::from(len & 0x3f) << 8) | usize::from(lo);
                if target >= packet.len() {
                    return None;
                }
                return Some(pos + 2);
            }
            0x00 => {
                let label_len = usize::from(len);
                bytes = bytes.checked_add(label_len + 1)?;
                if bytes > MAX_DNS_NAME_LEN + 1 {
                    return None;
                }
                pos = pos.checked_add(1 + label_len)?;
                if pos > packet.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

fn parse_packet(packet: &[u8]) -> Vec<DnsRecord> {
    if packet.len() < 12 {
        return Vec::new();
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // RFC 6762 drops anything but a response with opcode 0 and rcode 0
    if (flags & 0x8000) == 0 || (flags & 0x780f) != 0 {
        return Vec::new();
    }
    let qdcount = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
    let total_rr = usize::from(u16::from_be_bytes([packet[6], packet[7]]))
        + usize::from(u16::from_be_bytes([packet[8], packet[9]]))
        + usize::from(u16::from_be_bytes([packet[10], packet[11]]));
    let mut pos = 12usize;
    for _ in 0..qdcount {
        let Some(next) = skip_name(packet, pos) else {
            return Vec::new();
        };
        let Some(after) = next.checked_add(4) else {
            return Vec::new();
        };
        if after > packet.len() {
            return Vec::new();
        }
        pos = after;
    }

    let mut records = Vec::new();
    for _ in 0..total_rr {
        let name_start = pos;
        let Some(next) = skip_name(packet, pos) else {
            break;
        };
        let Some(rdata_start) = next.checked_add(10) else {
            break;
        };
        if rdata_start > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        // strip RFC 6762 cache-flush high bit from RR class
        let rclass = u16::from_be_bytes([packet[next + 2], packet[next + 3]]) & 0x7fff;
        let ttl = u32::from_be_bytes([
            packet[next + 4],
            packet[next + 5],
            packet[next + 6],
            packet[next + 7],
        ]);
        let rdlen = usize::from(u16::from_be_bytes([packet[next + 8], packet[next + 9]]));
        let Some(rdata_end) = rdata_start.checked_add(rdlen) else {
            break;
        };
        if rdata_end > packet.len() {
            break;
        }
        pos = rdata_end;
        if rclass != CLASS_IN
            || !matches!(rtype, TYPE_PTR | TYPE_SRV | TYPE_TXT | TYPE_A | TYPE_AAAA)
        {
            continue;
        }
        let Some((name, _)) = read_name(packet, name_start) else {
            break;
        };
        let parsed = match rtype {
            TYPE_PTR
                if name
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(SERVICE_TYPE) =>
            {
                read_name(packet, rdata_start)
                    .filter(|&(_, next)| next <= rdata_end)
                    .map(|(target, _)| RecordData::Ptr(target))
            }
            TYPE_SRV if rdlen >= 6 && is_cast_service(&name) => {
                let port = u16::from_be_bytes([packet[rdata_start + 4], packet[rdata_start + 5]]);
                read_name(packet, rdata_start + 6)
                    .filter(|&(_, next)| next <= rdata_end)
                    .map(|(target, _)| RecordData::Srv { port, target })
            }
            TYPE_TXT if is_cast_service(&name) => Some(parse_txt(&packet[rdata_start..rdata_end])),
            TYPE_A if rdlen == 4 => Some(RecordData::Addr(IpAddr::V4(Ipv4Addr::new(
                packet[rdata_start],
                packet[rdata_start + 1],
                packet[rdata_start + 2],
                packet[rdata_start + 3],
            )))),
            TYPE_AAAA if rdlen == 16 => <[u8; 16]>::try_from(&packet[rdata_start..rdata_end])
                .ok()
                .map(|raw| RecordData::Addr(IpAddr::V6(Ipv6Addr::from(raw)))),
            _ => None,
        };
        if let Some(data) = parsed {
            records.push(DnsRecord { name, ttl, data });
        }
    }
    records
}

fn parse_txt(rdata: &[u8]) -> RecordData {
    let mut pos = 0usize;
    let mut id = None;
    let mut name = None;
    let mut model = None;
    while pos < rdata.len() {
        let len = usize::from(rdata[pos]);
        pos += 1;
        if pos + len > rdata.len() {
            break;
        }
        let entry = &rdata[pos..pos + len];
        pos += len;
        if let Some(eq) = entry.iter().position(|&b| b == b'=') {
            let key = &entry[..eq];
            let val = &entry[eq + 1..];
            if !val.is_empty() {
                if key.eq_ignore_ascii_case(b"id") {
                    id = Some(String::from_utf8_lossy(val).into_owned());
                } else if key.eq_ignore_ascii_case(b"fn") {
                    name = Some(String::from_utf8_lossy(val).into_owned());
                } else if key.eq_ignore_ascii_case(b"md") {
                    model = Some(String::from_utf8_lossy(val).into_owned());
                }
            }
        }
    }
    RecordData::Txt { id, name, model }
}

fn strip_service_suffix(name: &str) -> Option<&str> {
    let trimmed = name.trim_end_matches('.');
    if trimmed.len() <= SERVICE_SUFFIX.len() {
        return None;
    }
    let split = trimmed.len() - SERVICE_SUFFIX.len();
    (trimmed.is_char_boundary(split) && trimmed[split..].eq_ignore_ascii_case(SERVICE_SUFFIX))
        .then(|| &trimmed[..split])
}

fn is_cast_service(name: &str) -> bool {
    strip_service_suffix(name).is_some()
}

fn service_instance_name(full: &str) -> &str {
    strip_service_suffix(full).unwrap_or_else(|| full.trim_end_matches('.'))
}

fn expiry(now: Instant, ttl: u32) -> Instant {
    now + Duration::from_secs(u64::from(ttl.min(MAX_TTL_SECS))) + TTL_GRACE
}

#[derive(Debug)]
struct ServiceEntry {
    full_name: String,
    instance_display: String,
    seen_order: u64,
    expires: Instant,
    id: Option<String>,
    friendly_name: Option<String>,
    model: Option<String>,
    /// Lowercased, matching the `hosts` keys.
    target: Option<String>,
    port: Option<u16>,
    has_txt: bool,
}

#[derive(Debug, Default)]
struct HostAddrs {
    v4: Option<(Ipv4Addr, Instant)>,
    v6: Option<(Ipv6Addr, Instant)>,
}

impl HostAddrs {
    /// IPv4 first, as a link-local IPv6 address without a scope ID can't be connected to.
    fn best(&self) -> Option<IpAddr> {
        self.v4
            .map(|(ip, _)| IpAddr::V4(ip))
            .or_else(|| self.v6.map(|(ip, _)| IpAddr::V6(ip)))
    }

    fn prune_expired(&mut self, now: Instant) -> bool {
        let prev = self.best();
        if self.v4.is_some_and(|(_, exp)| now >= exp) {
            self.v4 = None;
        }
        if self.v6.is_some_and(|(_, exp)| now >= exp) {
            self.v6 = None;
        }
        self.best() != prev
    }

    fn is_empty(&self) -> bool {
        self.v4.is_none() && self.v6.is_none()
    }
}

#[derive(Debug, Default)]
struct DiscoveryCache {
    services: HashMap<String, ServiceEntry>,
    hosts: HashMap<String, HostAddrs>,
    next_order: u64,
    last_prune: Option<Instant>,
}

impl DiscoveryCache {
    fn host_addr(&self, target: Option<&str>) -> Option<IpAddr> {
        self.hosts.get(target?).and_then(HostAddrs::best)
    }

    fn ensure_service(
        &mut self,
        full_name: &str,
        expires: Instant,
    ) -> Option<(&mut ServiceEntry, bool)> {
        let trimmed = full_name.trim_end_matches('.');
        let key = trimmed.to_ascii_lowercase();
        if !self.services.contains_key(&key) && self.services.len() >= MAX_SERVICES {
            // make room from names that never resolved, so a flood of bare names can't lock real devices out
            let victim = self
                .services
                .iter()
                .filter(|(_, svc)| self.host_addr(svc.target.as_deref()).is_none())
                .min_by_key(|(_, svc)| svc.expires)
                .map(|(k, _)| k.clone())?;
            self.services.remove(&victim);
        }
        self.next_order += 1;
        let mut created = false;
        let svc = self.services.entry(key).or_insert_with(|| {
            created = true;
            ServiceEntry {
                full_name: trimmed.to_owned(),
                instance_display: service_instance_name(trimmed).to_owned(),
                seen_order: self.next_order,
                expires,
                id: None,
                friendly_name: None,
                model: None,
                target: None,
                port: None,
                has_txt: false,
            }
        });
        svc.expires = svc.expires.max(expires);
        Some((svc, created))
    }

    fn is_referenced_host(&self, host_key: &str) -> bool {
        self.services
            .values()
            .any(|svc| svc.target.as_deref() == Some(host_key))
    }

    fn prune_unreferenced_hosts(&mut self) {
        let referenced: HashSet<&str> = self
            .services
            .values()
            .filter_map(|svc| svc.target.as_deref())
            .collect();
        self.hosts
            .retain(|host, _| referenced.contains(host.as_str()));
    }

    fn prune_expired(&mut self, now: Instant) -> bool {
        self.last_prune = Some(now);
        let before = self.services.len();
        self.services.retain(|_, svc| now < svc.expires);
        let mut changed = self.services.len() != before;
        if changed {
            self.prune_unreferenced_hosts();
        }
        self.hosts.retain(|_, addrs| {
            changed |= addrs.prune_expired(now);
            !addrs.is_empty()
        });
        changed
    }

    fn apply(&mut self, records: &[DnsRecord]) -> (Vec<(String, u16)>, bool) {
        self.apply_at(records, Instant::now())
    }

    fn apply_at(&mut self, records: &[DnsRecord], now: Instant) -> (Vec<(String, u16)>, bool) {
        let mut touched_services: Vec<String> = Vec::new();
        let mut changed = false;
        let mut prune_hosts = false;
        for rec in records {
            match &rec.data {
                RecordData::Ptr(target)
                    if rec
                        .name
                        .trim_end_matches('.')
                        .eq_ignore_ascii_case(SERVICE_TYPE) =>
                {
                    let key = target.trim_end_matches('.').to_ascii_lowercase();
                    if rec.ttl == 0 {
                        if self.services.remove(&key).is_some() {
                            changed = true;
                            prune_hosts = true;
                        }
                    } else if is_cast_service(target)
                        && let Some((_, created)) =
                            self.ensure_service(target, expiry(now, rec.ttl))
                    {
                        changed |= created;
                        touched_services.push(key);
                    }
                }
                RecordData::Srv { port, target } if is_cast_service(&rec.name) => {
                    let key = rec.name.trim_end_matches('.').to_ascii_lowercase();
                    if rec.ttl == 0 {
                        if self.services.remove(&key).is_some() {
                            changed = true;
                            prune_hosts = true;
                        }
                    } else if let Some((svc, created)) =
                        self.ensure_service(&rec.name, expiry(now, rec.ttl))
                    {
                        let target = target.trim_end_matches('.').to_ascii_lowercase();
                        let next_target = (!target.is_empty()).then_some(target);
                        let target_changed = svc.target.as_deref() != next_target.as_deref();
                        if created || svc.port != Some(*port) || target_changed {
                            if target_changed && svc.target.is_some() {
                                prune_hosts = true;
                            }
                            svc.port = Some(*port);
                            svc.target = next_target;
                            changed = true;
                        }
                        touched_services.push(key);
                    }
                }
                RecordData::Txt { id, name, model } if is_cast_service(&rec.name) => {
                    let key = rec.name.trim_end_matches('.').to_ascii_lowercase();
                    if rec.ttl == 0 {
                        if let Some(svc) = self.services.get_mut(&key)
                            && (svc.has_txt || svc.id.is_some() || svc.friendly_name.is_some())
                        {
                            svc.id = None;
                            svc.friendly_name = None;
                            svc.model = None;
                            svc.has_txt = false;
                            changed = true;
                        }
                    } else if let Some((svc, created)) =
                        self.ensure_service(&rec.name, expiry(now, rec.ttl))
                        && (created
                            || svc.id != *id
                            || svc.friendly_name != *name
                            || svc.model != *model
                            || !svc.has_txt)
                    {
                        svc.id = id.clone();
                        svc.friendly_name = name.clone();
                        svc.model = model.clone();
                        svc.has_txt = true;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if prune_hosts {
            self.prune_unreferenced_hosts();
        }
        if self
            .last_prune
            .is_none_or(|last| now.saturating_duration_since(last) >= PRUNE_INTERVAL)
        {
            changed |= self.prune_expired(now);
        }
        for rec in records {
            if let RecordData::Addr(ip) = &rec.data {
                let key = rec.name.trim_end_matches('.').to_ascii_lowercase();
                if rec.ttl == 0 {
                    if let Some(addrs) = self.hosts.get_mut(&key) {
                        let prev = addrs.best();
                        match ip {
                            IpAddr::V4(v4) if addrs.v4.is_some_and(|(cur, _)| cur == *v4) => {
                                addrs.v4 = None;
                            }
                            IpAddr::V6(v6) if addrs.v6.is_some_and(|(cur, _)| cur == *v6) => {
                                addrs.v6 = None;
                            }
                            _ => {}
                        }
                        if addrs.best() != prev {
                            changed = true;
                        }
                        if addrs.is_empty() {
                            self.hosts.remove(&key);
                        }
                    }
                } else if is_local_ip(*ip)
                    && self.is_referenced_host(&key)
                    && (self.hosts.contains_key(&key) || self.hosts.len() < MAX_HOSTS)
                {
                    let expires = expiry(now, rec.ttl);
                    let addrs = self.hosts.entry(key).or_default();
                    let prev = addrs.best();
                    match ip {
                        IpAddr::V4(v4) => addrs.v4 = Some((*v4, expires)),
                        IpAddr::V6(v6) => addrs.v6 = Some((*v6, expires)),
                    }
                    if addrs.best() != prev {
                        changed = true;
                    }
                }
            }
        }

        let mut followups = Vec::new();
        let mut seen = HashSet::new();
        for key in touched_services {
            if !seen.insert(key.clone()) {
                continue;
            }
            let Some(svc) = self.services.get(&key) else {
                continue;
            };
            if svc.port.is_none() {
                followups.push((svc.full_name.clone(), TYPE_SRV));
            }
            if !svc.has_txt {
                followups.push((svc.full_name.clone(), TYPE_TXT));
            }
            if let Some(target) = &svc.target
                && self.host_addr(Some(target)).is_none()
            {
                followups.push((target.clone(), TYPE_A));
            }
        }
        (followups, changed)
    }

    /// First-seen wins when one device answers on two interfaces.
    fn snapshot(&self) -> Vec<CastDevice> {
        let mut entries: Vec<&ServiceEntry> = self.services.values().collect();
        entries.sort_by_key(|entry| entry.seen_order);
        let mut seen_ids = HashSet::new();
        let mut devices = Vec::new();
        for entry in entries {
            let Some(port) = entry.port.filter(|&p| p != 0) else {
                continue;
            };
            let Some(addr) = self
                .host_addr(entry.target.as_deref())
                .filter(|&ip| is_local_ip(ip))
            else {
                continue;
            };
            let id = entry
                .id
                .clone()
                .unwrap_or_else(|| entry.instance_display.clone());
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let name = entry
                .friendly_name
                .clone()
                .unwrap_or_else(|| entry.instance_display.clone());
            let model = entry.model.as_ref().filter(|m| **m != name).cloned();
            devices.push(CastDevice {
                id,
                name,
                model,
                addr,
                port,
            });
        }
        devices.sort_by_cached_key(|d| (sort_key(&d.name), d.name.clone(), d.id.clone()));
        devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_labels(buf: &mut Vec<u8>, name: &str) {
        for label in name.trim_end_matches('.').split('.') {
            buf.push(label.len() as u8);
            buf.extend_from_slice(label.as_bytes());
        }
        buf.push(0);
    }

    fn push_rr_header(buf: &mut Vec<u8>, rtype: u16, rclass: u16, ttl: u32, rdlen: u16) {
        buf.extend_from_slice(&rtype.to_be_bytes());
        buf.extend_from_slice(&rclass.to_be_bytes());
        buf.extend_from_slice(&ttl.to_be_bytes());
        buf.extend_from_slice(&rdlen.to_be_bytes());
    }

    fn push_ptr(buf: &mut Vec<u8>, offset: u16) {
        buf.extend_from_slice(&(0xc000 | offset).to_be_bytes());
    }

    fn dns_response_header(ancount: u16, arcount: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0x8400u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&ancount.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&arcount.to_be_bytes());
        pkt
    }

    #[test]
    fn parses_ptr_srv_txt_a_with_compressed_names() {
        let mut pkt = dns_response_header(1, 3);
        let service_offset = pkt.len() as u16;
        push_labels(&mut pkt, "_googlecast._tcp.local");
        // PTR answer pointing to compressed instance name "Chromecast-1" + service_offset
        let instance_label = b"Chromecast-1";
        push_rr_header(
            &mut pkt,
            TYPE_PTR,
            CLASS_IN,
            120,
            (1 + instance_label.len() + 2) as u16,
        );
        let instance_offset = pkt.len() as u16;
        pkt.push(instance_label.len() as u8);
        pkt.extend_from_slice(instance_label);
        push_ptr(&mut pkt, service_offset);

        // SRV additional using pointer to instance_offset and dynamic group port 32010
        push_ptr(&mut pkt, instance_offset);
        let mut srv_target = Vec::new();
        push_labels(&mut srv_target, "cast-box.local");
        push_rr_header(
            &mut pkt,
            TYPE_SRV,
            CLASS_QU,
            120,
            (6 + srv_target.len()) as u16,
        );
        pkt.extend_from_slice(&[0, 0, 0, 0]);
        pkt.extend_from_slice(&32010u16.to_be_bytes());
        let host_offset = pkt.len() as u16;
        pkt.extend_from_slice(&srv_target);

        // TXT additional with id, fn and md keys
        push_ptr(&mut pkt, instance_offset);
        let txt: [&[u8]; 3] = [b"id=dev-abc", b"fn=Living Room", b"md=Google Nest Mini"];
        let txt_len = txt.iter().map(|e| 1 + e.len()).sum::<usize>() as u16;
        push_rr_header(&mut pkt, TYPE_TXT, CLASS_QU, 120, txt_len);
        for entry in txt {
            pkt.push(entry.len() as u8);
            pkt.extend_from_slice(entry);
        }

        // A additional using pointer to host_offset
        push_ptr(&mut pkt, host_offset);
        push_rr_header(&mut pkt, TYPE_A, CLASS_QU, 120, 4);
        pkt.extend_from_slice(&[192, 168, 1, 42]);

        let records = parse_packet(&pkt);
        assert_eq!(records.len(), 4);

        // Unrelated PTR/SRV/TXT records are skipped without allocating RecordData.
        let mut noisy = dns_response_header(3, 0);
        push_labels(&mut noisy, "_airplay._tcp.local");
        let mut airplay_target = Vec::new();
        push_labels(&mut airplay_target, "AppleTV._airplay._tcp.local");
        push_rr_header(
            &mut noisy,
            TYPE_PTR,
            CLASS_IN,
            120,
            airplay_target.len() as u16,
        );
        noisy.extend_from_slice(&airplay_target);
        push_labels(&mut noisy, "AppleTV._airplay._tcp.local");
        let mut srv_host = Vec::new();
        push_labels(&mut srv_host, "appletv.local");
        push_rr_header(
            &mut noisy,
            TYPE_SRV,
            CLASS_IN,
            120,
            (6 + srv_host.len()) as u16,
        );
        noisy.extend_from_slice(&[0, 0, 0, 0, 0x1b, 0x58]);
        noisy.extend_from_slice(&srv_host);
        push_labels(&mut noisy, "AppleTV._airplay._tcp.local");
        push_rr_header(&mut noisy, TYPE_TXT, CLASS_IN, 120, 7);
        noisy.push(6);
        noisy.extend_from_slice(b"fn=TV1");
        assert!(parse_packet(&noisy).is_empty());
        let mut cache = DiscoveryCache::default();
        let (followups, changed) = cache.apply(&records);
        assert!(followups.is_empty());
        assert!(changed);
        assert_eq!(
            cache.snapshot(),
            vec![CastDevice {
                id: "dev-abc".into(),
                name: "Living Room".into(),
                model: Some("Google Nest Mini".into()),
                addr: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)),
                port: 32010,
            }]
        );
    }

    #[test]
    fn txt_reads_model_and_skips_an_empty_one() {
        assert_eq!(
            parse_txt(b"\x0dMD=Chromecast\x06fn=Den"),
            RecordData::Txt {
                id: None,
                name: Some("Den".into()),
                model: Some("Chromecast".into()),
            }
        );
        assert_eq!(
            parse_txt(b"\x03md=\x06fn=Den"),
            RecordData::Txt {
                id: None,
                name: Some("Den".into()),
                model: None,
            }
        );
    }

    #[test]
    fn rejects_decompression_pointer_loops_and_deep_chains() {
        // direct self-loop at offset 12
        let mut self_loop = vec![0u8; 12];
        push_ptr(&mut self_loop, 12);
        assert_eq!(read_name(&self_loop, 12), None);

        // two-node pointer cycle between offsets 12 and 14
        let mut cycle = vec![0u8; 12];
        push_ptr(&mut cycle, 14);
        push_ptr(&mut cycle, 12);
        assert_eq!(read_name(&cycle, 12), None);

        // chain of exactly 16 hops succeeds; 17 hops is rejected
        let build_chain = |hops: usize| {
            let mut pkt = vec![0u8; 12];
            push_labels(&mut pkt, "ok.local");
            let mut target = 12u16;
            for _ in 0..hops {
                let here = pkt.len() as u16;
                push_ptr(&mut pkt, target);
                target = here;
            }
            (pkt, usize::from(target))
        };
        let (ok_pkt, ok_start) = build_chain(MAX_POINTER_HOPS);
        assert_eq!(
            read_name(&ok_pkt, ok_start),
            Some(("ok.local".into(), ok_start + 2))
        );

        let (bad_pkt, bad_start) = build_chain(MAX_POINTER_HOPS + 1);
        assert_eq!(read_name(&bad_pkt, bad_start), None);
    }

    #[test]
    fn evicts_device_on_zero_ttl_goodbye() {
        let mut cache = DiscoveryCache::default();
        let inst = "Nest._googlecast._tcp.local";
        let records = vec![
            DnsRecord {
                name: SERVICE_TYPE.into(),
                ttl: 120,
                data: RecordData::Ptr(inst.into()),
            },
            DnsRecord {
                name: inst.into(),
                ttl: 120,
                data: RecordData::Srv {
                    port: 8009,
                    target: "nest.local".into(),
                },
            },
            DnsRecord {
                name: inst.into(),
                ttl: 120,
                data: RecordData::Txt {
                    id: Some("id-1".into()),
                    name: Some("Kitchen".into()),
                    model: Some("Kitchen".into()),
                },
            },
            DnsRecord {
                name: "nest.local".into(),
                ttl: 120,
                data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))),
            },
        ];
        cache.apply(&records);
        let devices = cache.snapshot();
        assert_eq!(devices.len(), 1);
        // a model that only repeats the name is left out
        assert_eq!(devices[0].model, None);

        // PTR goodbye evicts the service immediately
        cache.apply(&[DnsRecord {
            name: SERVICE_TYPE.into(),
            ttl: 0,
            data: RecordData::Ptr(inst.into()),
        }]);
        assert!(cache.snapshot().is_empty());

        // re-add and verify A goodbye also removes reachability
        cache.apply(&records);
        assert_eq!(cache.snapshot().len(), 1);
        cache.apply(&[DnsRecord {
            name: "nest.local".into(),
            ttl: 0,
            data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))),
        }]);
        assert!(cache.snapshot().is_empty());
    }

    #[test]
    fn guards_local_ips_and_rejects_port_zero() {
        for ok in [
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.50",
            "169.254.10.20",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "febf::abcd",
        ] {
            let ip: IpAddr = ok.parse().expect("valid ip");
            assert!(is_local_ip(ip), "expected local: {ok}");
        }
        for bad in [
            "8.8.8.8",
            "1.1.1.1",
            "127.0.0.1",
            "0.0.0.0",
            "172.15.255.255",
            "172.32.0.1",
            "100.64.0.1",
            "224.0.0.251",
            "::1",
            "::",
            "2001:db8::1",
            "ff02::fb",
            "::ffff:192.168.1.1",
        ] {
            let ip: IpAddr = bad.parse().expect("valid ip");
            assert!(!is_local_ip(ip), "expected non-local: {bad}");
        }

        let mut cache = DiscoveryCache::default();
        cache.apply(&[
            DnsRecord {
                name: "Pub._googlecast._tcp.local".into(),
                ttl: 120,
                data: RecordData::Srv {
                    port: 8009,
                    target: "pub.local".into(),
                },
            },
            DnsRecord {
                name: "pub.local".into(),
                ttl: 120,
                data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
            },
            DnsRecord {
                name: "Zero._googlecast._tcp.local".into(),
                ttl: 120,
                data: RecordData::Srv {
                    port: 0,
                    target: "zero.local".into(),
                },
            },
            DnsRecord {
                name: "zero.local".into(),
                ttl: 120,
                data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9))),
            },
        ]);
        assert!(cache.snapshot().is_empty());
    }

    #[test]
    fn deduplicates_first_seen_by_id_and_sorts_by_name() {
        let mut cache = DiscoveryCache::default();
        let add = |cache: &mut DiscoveryCache,
                   inst: &str,
                   host: &str,
                   ip: [u8; 4],
                   id: &str,
                   name: &str| {
            cache.apply(&[
                DnsRecord {
                    name: inst.into(),
                    ttl: 120,
                    data: RecordData::Srv {
                        port: 8009,
                        target: host.into(),
                    },
                },
                DnsRecord {
                    name: inst.into(),
                    ttl: 120,
                    data: RecordData::Txt {
                        id: Some(id.into()),
                        name: Some(name.into()),
                        model: None,
                    },
                },
                DnsRecord {
                    name: host.into(),
                    ttl: 120,
                    data: RecordData::Addr(IpAddr::V4(Ipv4Addr::from(ip))),
                },
            ]);
        };
        add(
            &mut cache,
            "A._googlecast._tcp.local",
            "a.local",
            [192, 168, 1, 10],
            "dup",
            "Speaker 10",
        );
        // same device seen on a second interface must keep the first-seen address
        add(
            &mut cache,
            "B._googlecast._tcp.local",
            "b.local",
            [10, 0, 0, 10],
            "dup",
            "Speaker 10",
        );
        add(
            &mut cache,
            "C._googlecast._tcp.local",
            "c.local",
            [192, 168, 1, 2],
            "id-2",
            "Speaker 2",
        );
        add(
            &mut cache,
            "D._googlecast._tcp.local",
            "d.local",
            [192, 168, 1, 3],
            "id-3",
            "bedroom",
        );

        let found = cache.snapshot();
        let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["bedroom", "Speaker 2", "Speaker 10"]);
        let dup = found.iter().find(|d| d.id == "dup").expect("dup device");
        assert_eq!(dup.addr, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)));
    }

    #[test]
    fn requests_targeted_followups_when_ptr_omits_additionals() {
        let mut cache = DiscoveryCache::default();
        let inst = "Mini._googlecast._tcp.local";
        let (followups, changed) = cache.apply(&[DnsRecord {
            name: SERVICE_TYPE.into(),
            ttl: 120,
            data: RecordData::Ptr(inst.into()),
        }]);
        assert!(changed);
        assert!(followups.contains(&(inst.into(), TYPE_SRV)));
        assert!(followups.contains(&(inst.into(), TYPE_TXT)));

        let (more, changed) = cache.apply(&[
            DnsRecord {
                name: inst.into(),
                ttl: 120,
                data: RecordData::Srv {
                    port: 8009,
                    target: "mini.local".into(),
                },
            },
            DnsRecord {
                name: inst.into(),
                ttl: 120,
                data: RecordData::Txt {
                    id: Some("mini-id".into()),
                    name: Some("Mini".into()),
                    model: None,
                },
            },
        ]);
        assert!(changed);
        assert_eq!(more, vec![("mini.local".into(), TYPE_A)]);
    }

    #[test]
    fn builds_qu_query_with_unicast_bit() {
        let pkt = build_query(&[(SERVICE_TYPE, TYPE_PTR)]);
        assert_eq!(u16::from_be_bytes([pkt[4], pkt[5]]), 1);
        let (name, next) = read_name(&pkt, 12).expect("valid question name");
        assert_eq!(name, SERVICE_TYPE);
        assert_eq!(u16::from_be_bytes([pkt[next], pkt[next + 1]]), TYPE_PTR);
        assert_eq!(u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]), CLASS_QU);
    }

    #[test]
    fn rejects_rdata_overrun_in_ptr_srv_and_oversize_lossy_utf8_names() {
        // PTR with rdlen == 0 followed by a valid A record must not read past rdata_end
        let mut pkt = dns_response_header(2, 0);
        push_labels(&mut pkt, SERVICE_TYPE);
        push_rr_header(&mut pkt, TYPE_PTR, CLASS_IN, 120, 0);
        push_labels(&mut pkt, "ok.local");
        push_rr_header(&mut pkt, TYPE_A, CLASS_IN, 120, 4);
        pkt.extend_from_slice(&[192, 168, 1, 7]);
        let records = parse_packet(&pkt);
        assert_eq!(records.len(), 1);
        assert!(matches!(records[0].data, RecordData::Addr(_)));

        // SRV with rdlen == 6 (missing target) followed by an A record must not overrun
        let mut srv_pkt = dns_response_header(2, 0);
        push_labels(&mut srv_pkt, "Box._googlecast._tcp.local");
        push_rr_header(&mut srv_pkt, TYPE_SRV, CLASS_IN, 120, 6);
        srv_pkt.extend_from_slice(&[0, 0, 0, 0, 0x1f, 0x49]);
        push_labels(&mut srv_pkt, "box.local");
        push_rr_header(&mut srv_pkt, TYPE_A, CLASS_IN, 120, 4);
        srv_pkt.extend_from_slice(&[192, 168, 1, 8]);
        let srv_records = parse_packet(&srv_pkt);
        assert_eq!(srv_records.len(), 1);
        assert!(matches!(srv_records[0].data, RecordData::Addr(_)));

        // PTR with a truncated 1-byte compression pointer at rdata_end must not read the next record
        let mut ptr_trunc = dns_response_header(2, 0);
        push_labels(&mut ptr_trunc, SERVICE_TYPE);
        push_rr_header(&mut ptr_trunc, TYPE_PTR, CLASS_IN, 120, 1);
        ptr_trunc.push(0xc0);
        push_labels(&mut ptr_trunc, "ok.local");
        push_rr_header(&mut ptr_trunc, TYPE_A, CLASS_IN, 120, 4);
        ptr_trunc.extend_from_slice(&[192, 168, 1, 9]);
        let ptr_trunc_records = parse_packet(&ptr_trunc);
        assert_eq!(ptr_trunc_records.len(), 1);
        assert!(matches!(ptr_trunc_records[0].data, RecordData::Addr(_)));

        // invalid UTF-8 bytes expand 3x under from_utf8_lossy; 90 invalid bytes (270 UTF-8 bytes) must be rejected
        let mut lossy = Vec::new();
        for _ in 0..3 {
            lossy.push(30);
            lossy.extend(std::iter::repeat_n(0xff, 30));
        }
        lossy.push(0);
        assert_eq!(read_name(&lossy, 0), None);
    }

    #[test]
    fn ignores_unrelated_hosts_enforces_caps_and_expires_host_ttls() {
        let mut cache = DiscoveryCache::default();
        let t0 = Instant::now();
        // unrelated AirPlay/printer records must not enter cache or trigger a snapshot
        let (followups, changed) = cache.apply_at(
            &[
                DnsRecord {
                    name: "_airplay._tcp.local".into(),
                    ttl: 120,
                    data: RecordData::Ptr("TV._airplay._tcp.local".into()),
                },
                DnsRecord {
                    name: "TV._airplay._tcp.local".into(),
                    ttl: 120,
                    data: RecordData::Srv {
                        port: 7000,
                        target: "tv.local".into(),
                    },
                },
                DnsRecord {
                    name: "printer.local".into(),
                    ttl: 120,
                    data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))),
                },
            ],
            t0,
        );
        assert!(followups.is_empty());
        assert!(!changed);
        assert!(cache.services.is_empty());
        assert!(cache.hosts.is_empty());

        // A arriving before SRV in the same packet still resolves, and duplicate refreshes stay unchanged
        let same_pkt = vec![
            DnsRecord {
                name: "early.local".into(),
                ttl: 120,
                data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 60))),
            },
            DnsRecord {
                name: "Early._googlecast._tcp.local".into(),
                ttl: 120,
                data: RecordData::Srv {
                    port: 8009,
                    target: "early.local".into(),
                },
            },
            DnsRecord {
                name: "Early._googlecast._tcp.local".into(),
                ttl: 120,
                data: RecordData::Txt {
                    id: Some("early-id".into()),
                    name: Some("Early".into()),
                    model: None,
                },
            },
        ];
        let (followups, changed) = cache.apply_at(&same_pkt, t0);
        assert!(followups.is_empty());
        assert!(changed);
        assert_eq!(cache.snapshot().len(), 1);
        let (_, changed_again) = cache.apply_at(&same_pkt, t0 + Duration::from_secs(1));
        assert!(!changed_again);

        // switching SRV target prunes the old unreferenced host
        let (_, target_changed) = cache.apply_at(
            &[DnsRecord {
                name: "Early._googlecast._tcp.local".into(),
                ttl: 120,
                data: RecordData::Srv {
                    port: 8009,
                    target: "moved.local".into(),
                },
            }],
            t0 + Duration::from_secs(2),
        );
        assert!(target_changed);
        assert!(!cache.hosts.contains_key("early.local"));

        // cap services at MAX_SERVICES while still allowing updates and TTL=0 eviction
        let mut capped = DiscoveryCache::default();
        for i in 0..(MAX_SERVICES + 20) {
            capped.apply_at(
                &[DnsRecord {
                    name: SERVICE_TYPE.into(),
                    ttl: 120,
                    data: RecordData::Ptr(format!("Dev{i}._googlecast._tcp.local")),
                }],
                t0,
            );
        }
        assert_eq!(capped.services.len(), MAX_SERVICES);
        // unresolved names make room, so the newest still gets in
        let newest = format!("dev{}._googlecast._tcp.local", MAX_SERVICES + 19);
        assert!(capped.services.contains_key(&newest));

        // a service nobody refreshes expires after its TTL plus grace
        let ttl_end = t0 + Duration::from_secs(120) + TTL_GRACE;
        assert!(!capped.prune_expired(ttl_end - Duration::from_secs(1)));
        assert!(capped.prune_expired(ttl_end));
        assert!(capped.services.is_empty());

        // host TTL expiration clears reachability without waiting for a goodbye packet
        let mut exp_cache = DiscoveryCache::default();
        let inst = "Speaker._googlecast._tcp.local";
        exp_cache.apply_at(
            &[
                DnsRecord {
                    name: inst.into(),
                    ttl: 60,
                    data: RecordData::Srv {
                        port: 8009,
                        target: "speaker.local".into(),
                    },
                },
                DnsRecord {
                    name: "speaker.local".into(),
                    ttl: 5,
                    data: RecordData::Addr(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55))),
                },
            ],
            t0,
        );
        assert_eq!(exp_cache.snapshot().len(), 1);
        // the grace keeps a device listed through one lost reply
        assert!(!exp_cache.prune_expired(t0 + Duration::from_secs(6)));
        assert!(exp_cache.prune_expired(t0 + Duration::from_secs(6) + TTL_GRACE));
        assert!(exp_cache.snapshot().is_empty());
    }

    #[test]
    fn throttles_and_caps_followup_queries() {
        let mut asked = HashMap::new();
        let t0 = Instant::now();
        let batch: Vec<(String, u16)> = (0..(MAX_ASKED + 20))
            .map(|i| (format!("Dev{i}._googlecast._tcp.local"), TYPE_SRV))
            .collect();
        let first = filter_followups(&mut asked, &batch, t0);
        assert!(!first.is_empty() && first.len() < batch.len());
        assert_eq!(asked.len(), first.len());
        let query = build_query(&first);
        assert!(query.len() <= MAX_QUERY_BYTES);
        // the next name would have pushed the packet over the cap
        assert!(query.len() + batch[first.len()].0.len() + 2 + 4 > MAX_QUERY_BYTES);

        // what didn't fit goes out next time, up to MAX_ASKED in flight
        let rest = filter_followups(&mut asked, &batch, t0);
        assert_eq!(rest[0].0, batch[first.len()].0);
        while !filter_followups(&mut asked, &batch, t0).is_empty() {}
        assert_eq!(asked.len(), MAX_ASKED);

        // same queries within cooldown are suppressed regardless of case
        let upper = vec![("DEV0._GOOGLECAST._TCP.LOCAL".into(), TYPE_SRV)];
        assert!(filter_followups(&mut asked, &upper, t0 + Duration::from_millis(500)).is_empty());

        // expired entries clear after FOLLOWUP_COOLDOWN so fresh followups can proceed
        let after = filter_followups(&mut asked, &upper, t0 + FOLLOWUP_COOLDOWN);
        assert_eq!(after.len(), 1);
        assert_eq!(asked.len(), 1);
    }

    #[test]
    fn strips_cast_service_suffix_consistently() {
        assert!(is_cast_service("Living Room._googlecast._tcp.local"));
        assert!(is_cast_service("Living Room._GOOGLECAST._TCP.LOCAL."));
        assert!(!is_cast_service("._googlecast._tcp.local"));
        assert!(!is_cast_service("_googlecast._tcp.local"));
        assert!(!is_cast_service("Speaker._airplay._tcp.local"));
        // non-ASCII string whose suffix split lands mid-character must not panic
        assert!(!is_cast_service("ééééééééééééé"));
        assert_eq!(
            service_instance_name("Café._GOOGLECAST._tcp.local."),
            "Café"
        );
        assert_eq!(service_instance_name("plain.local."), "plain.local");
    }

    #[test]
    fn disables_udp_connreset_on_real_socket() {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("udp socket");
        assert!(disable_udp_connreset(&sock));
    }

    #[test]
    fn classifies_transient_vs_fatal_udp_errors() {
        assert!(is_transient_udp_error(&std::io::Error::from(
            ErrorKind::WouldBlock
        )));
        assert!(is_transient_udp_error(&std::io::Error::from(
            ErrorKind::Interrupted
        )));
        assert!(is_transient_udp_error(&std::io::Error::from(
            ErrorKind::ConnectionReset
        )));
        assert!(!is_transient_udp_error(&std::io::Error::from(
            ErrorKind::NetworkDown
        )));
        assert!(!is_transient_udp_error(&std::io::Error::from_raw_os_error(
            WSAENETDOWN
        )));
        assert!(!is_transient_udp_error(&std::io::Error::from_raw_os_error(
            WSAENETRESET
        )));
    }

    async fn localhost_socket() -> UdpSocket {
        UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind localhost")
    }

    #[test]
    fn accepts_only_mdns_port_from_lan_senders() {
        assert!(is_mdns_source("192.168.1.20:5353".parse().expect("addr")));
        assert!(!is_mdns_source("192.168.1.20:40000".parse().expect("addr")));
        assert!(!is_mdns_source("8.8.8.8:5353".parse().expect("addr")));
    }

    #[test]
    fn skips_queries_and_error_responses() {
        let mut pkt = dns_response_header(1, 0);
        push_labels(&mut pkt, "ok.local");
        push_rr_header(&mut pkt, TYPE_A, CLASS_IN, 120, 4);
        pkt.extend_from_slice(&[192, 168, 1, 7]);
        assert_eq!(parse_packet(&pkt).len(), 1);
        for flags in [0x0000u16, 0x8403, 0x8c00] {
            let mut bad = pkt.clone();
            bad[2..4].copy_from_slice(&flags.to_be_bytes());
            assert!(parse_packet(&bad).is_empty(), "flags {flags:#06x}");
        }
    }

    #[tokio::test]
    async fn oversized_datagrams_never_evict_a_socket() {
        let sock = localhost_socket().await;
        let target = sock.local_addr().expect("addr");
        let sender = localhost_socket().await;
        let mut set = SocketSet::new(vec![sock], None);
        let mut buf = [0u8; 8];
        for _ in 0..(MAX_TRANSIENT_ERRORS + 4) {
            sender.send_to(&[0u8; 64], target).await.expect("send");
            let RecvEvent::Error { index, err } = set.recv_any(&mut buf).await else {
                panic!("a datagram larger than the buffer should fail with WSAEMSGSIZE");
            };
            assert_eq!(set.on_error(index, &err), ErrorAction::Continue);
        }
        assert_eq!(set.qu_sockets().len(), 1);
    }

    #[tokio::test]
    async fn evicts_broken_and_chronically_failing_sockets_until_empty() {
        let mut set = SocketSet::new(
            vec![localhost_socket().await, localhost_socket().await],
            Some(localhost_socket().await),
        );
        assert_eq!(set.qu_sockets().len(), 2);

        // permanent WinSock network-down error evicts immediately and updates qu_count
        let fatal = std::io::Error::from_raw_os_error(WSAENETDOWN);
        assert_eq!(set.on_error(0, &fatal), ErrorAction::Backoff);
        assert_eq!(set.qu_sockets().len(), 1);
        assert_eq!(set.sockets.len(), 2);

        // transient errors back off on the second hit and evict after MAX_TRANSIENT_ERRORS
        let transient = std::io::Error::from(ErrorKind::ConnectionReset);
        set.on_packet(1);
        assert_eq!(set.on_error(0, &transient), ErrorAction::Continue);
        for _ in 1..(MAX_TRANSIENT_ERRORS - 1) {
            assert_eq!(set.on_error(0, &transient), ErrorAction::Backoff);
        }
        // a healthy packet on socket 1 must not clear socket 0's error streak
        set.on_packet(1);
        assert_eq!(set.on_error(0, &transient), ErrorAction::Backoff);
        assert_eq!(set.qu_sockets().len(), 0);
        assert_eq!(set.sockets.len(), 1);

        // losing the final listener leaves an empty set for the query tick to reopen
        let reset = std::io::Error::from_raw_os_error(WSAENETRESET);
        assert_eq!(set.on_error(0, &reset), ErrorAction::Backoff);
        assert!(set.is_empty());
        assert_eq!(set.cursor, 0);
    }

    #[tokio::test]
    async fn recv_any_reads_packets_and_advances_cursor() {
        let s0 = localhost_socket().await;
        let s1 = localhost_socket().await;
        let target1 = s1.local_addr().expect("addr s1");
        let sender = localhost_socket().await;
        let from = sender.local_addr().expect("addr sender");
        let mut set = SocketSet::new(vec![s0, s1], None);
        sender.send_to(b"hello", target1).await.expect("send");

        let mut buf = [0u8; 64];
        match set.recv_any(&mut buf).await {
            RecvEvent::Packet { index, len, src } => {
                assert_eq!(index, 1);
                assert_eq!(&buf[..len], b"hello");
                assert_eq!(src, from);
                assert_eq!(set.cursor, 0);
            }
            RecvEvent::Error { err, .. } => panic!("unexpected recv error: {err}"),
        }
    }
}
