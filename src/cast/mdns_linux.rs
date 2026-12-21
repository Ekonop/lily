//! mDNS browser for Cast receivers: asks `_googlecast._tcp.local` who is on
//! the local network and keeps the answer up to date.
//!
//! One socket asks the question, one listens to the shared 5353 port the
//! receivers answer on, and both are plain UDP: nothing here needs a
//! privileged port, so no capability is asked for.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use socket2::{Domain, Protocol, Socket, Type};

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const SERVICE_TYPE: &str = "_googlecast._tcp.local";
const SERVICE_SUFFIX: &str = "._googlecast._tcp.local";

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
const CLASS_IN: u16 = 1;

/// How often the question is asked again, so a receiver that boots later is found.
const QUERY_EVERY: Duration = Duration::from_secs(3);
/// A record not heard again for this long is forgotten, as RFC 6762 asks.
const EXPIRE: Duration = Duration::from_secs(120);
/// How long a read waits before the loop looks at the clock again.
const READ_POLL: Duration = Duration::from_millis(200);

pub struct CastDevice {
    pub id: String,
    pub name: String,
    /// The TXT `md`, left out when it only repeats the name.
    pub model: Option<String>,
    pub addr: IpAddr,
    pub port: u16,
}

impl std::fmt::Debug for CastDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CastDevice")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("addr", &self.addr)
            .field("port", &self.port)
            .finish()
    }
}

impl PartialEq for CastDevice {
    fn eq(&self, other: &Self) -> bool {
        (self.id.as_str(), self.name.as_str(), self.addr, self.port)
            == (other.id.as_str(), other.name.as_str(), other.addr, other.port)
    }
}

impl Eq for CastDevice {}

impl Clone for CastDevice {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            name: self.name.clone(),
            model: self.model.clone(),
            addr: self.addr,
            port: self.port,
        }
    }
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
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    tokio::spawn(async move {
        struct Stopper(Arc<AtomicBool>);
        impl Drop for Stopper {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        // Aborting the async task drops this, which is what stops the thread.
        let _stopper = Stopper(stopping);
        let _ = tokio::task::spawn_blocking(move || run(&stop, on_change)).await;
    })
    .abort_handle()
}

/// What one receiver has said about itself so far.
#[derive(Default)]
struct Entry {
    name: Option<String>,
    id: Option<String>,
    model: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    addr: Option<Ipv4Addr>,
    seen: Option<Instant>,
}

impl Entry {
    fn device(&self) -> Option<CastDevice> {
        let (name, addr, port) = (self.name.clone()?, self.addr?, self.port?);
        if !is_local_ip(IpAddr::V4(addr)) || port == 0 {
            return None;
        }
        let id = self.id.clone().unwrap_or_else(|| name.clone());
        let model = self
            .model
            .clone()
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case(&name));
        Some(CastDevice {
            id,
            name,
            model,
            addr: IpAddr::V4(addr),
            port,
        })
    }
}

fn run(stop: &AtomicBool, on_change: impl Fn(Vec<CastDevice>)) {
    let (asker, listener) = match open_sockets() {
        Ok(sockets) => sockets,
        Err(e) => {
            log::warn!("could not browse for Cast receivers: {e}");
            return;
        }
    };
    let mut entries: HashMap<String, Entry> = HashMap::new();
    let mut last_asked = Instant::now() - QUERY_EVERY;
    let mut last_emitted: Vec<CastDevice> = Vec::new();
    let mut buf = [0u8; 9000];

    while !stop.load(Ordering::Relaxed) {
        if last_asked.elapsed() >= QUERY_EVERY {
            let _ = asker.send_to(&query(SERVICE_TYPE), SocketAddr::from((MDNS_ADDR, MDNS_PORT)));
            last_asked = Instant::now();
        }
        // A short read timeout keeps the loop answering the stop flag.
        let got = listener
            .recv_from(&mut buf)
            .map(|(len, _from)| len)
            .unwrap_or(0);
        if got > 0 {
            absorb(&buf[..got], &mut entries);
        }
        // Records not heard again are forgotten, as their TTL asks.
        let now = Instant::now();
        entries.retain(|_, entry| {
            entry
                .seen
                .is_none_or(|seen| now.saturating_duration_since(seen) < EXPIRE)
        });
        let mut devices: Vec<CastDevice> = entries.values().filter_map(Entry::device).collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name));
        if devices != last_emitted {
            last_emitted = devices.clone();
            on_change(devices);
        }
    }
}

/// The asking socket and the shared listening socket.
fn open_sockets() -> std::io::Result<(UdpSocket, UdpSocket)> {
    let asker = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?;
    asker.set_multicast_ttl_v4(255)?;
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    // Several programs listen on 5353; without this only the first would.
    let _ = socket.set_reuse_port(true);
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
    socket.set_read_timeout(Some(READ_POLL))?;
    let listener: UdpSocket = socket.into();
    // Each interface is joined by its own address, so a receiver on any LAN
    // answers; one address cannot stand for them all.
    for address in interfaces() {
        let _ = listener.join_multicast_v4(&MDNS_ADDR, &address);
    }
    Ok((asker, listener))
}

/// The machine's IPv4 interface addresses, so the multicast group is joined
/// on each of them.
fn interfaces() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    // SAFETY: `getifaddrs` fills `list` with a linked list of live entries,
    // freed below once; each `ifa_addr` points at a `sockaddr_in` when the
    // family says so.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut at = list;
        while !at.is_null() {
            let entry = &*at;
            if !entry.ifa_addr.is_null() && (*entry.ifa_addr).sa_family == libc::AF_INET as u16 {
                let sockaddr = &*(entry.ifa_addr as *const libc::sockaddr_in);
                let bytes = sockaddr.sin_addr.s_addr.to_ne_bytes();
                let address = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
                if !address.is_unspecified() {
                    found.push(address);
                }
            }
            at = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

/// A PTR question for `name`, with the unicast-response bit off as RFC 6762 asks.
fn query(name: &str) -> Vec<u8> {
    let mut packet = Vec::with_capacity(64);
    packet.extend_from_slice(&0u16.to_be_bytes()); // no id: one-shot query
    packet.extend_from_slice(&0u16.to_be_bytes()); // no flags
    packet.extend_from_slice(&1u16.to_be_bytes()); // one question
    packet.extend_from_slice(&[0, 0, 0, 0]);
    packet.extend_from_slice(&[0, 0, 0, 0]);
    write_name(&mut packet, name);
    packet.extend_from_slice(&TYPE_PTR.to_be_bytes());
    packet.extend_from_slice(&CLASS_IN.to_be_bytes());
    packet
}

fn write_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

/// One answer's worth of a packet.
struct Record<'a> {
    name: String,
    rtype: u16,
    data: &'a [u8],
    rdata_start: usize,
}

/// Reads a DNS name at `at`, following compression pointers within `packet`.
fn read_name(packet: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut jumps = 0;
    let mut after = None;
    loop {
        let len = *packet.get(at)? as usize;
        if len == 0 {
            at += 1;
            break;
        }
        // The top two bits mark a pointer to earlier in the same packet.
        if len & 0xc0 == 0xc0 {
            let low = *packet.get(at + 1)? as usize;
            let target = ((len & 0x3f) << 8) | low;
            if after.is_none() {
                after = Some(at + 2);
            }
            jumps += 1;
            if jumps > 16 || target >= packet.len() {
                return None;
            }
            at = target;
            continue;
        }
        let label = packet.get(at + 1..at + 1 + len)?;
        let label = std::str::from_utf8(label).ok()?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(label);
        at += 1 + len;
    }
    Some((name, after.unwrap_or(at)))
}

/// Reads every resource record in `packet`.
fn records(packet: &[u8]) -> Vec<Record<'_>> {
    let mut out = Vec::new();
    let Some(counts) = packet.get(4..12) else {
        return out;
    };
    let questions = u16::from_be_bytes([counts[0], counts[1]]) as usize;
    let answers = u16::from_be_bytes([counts[2], counts[3]]) as usize;
    let extra = u16::from_be_bytes([counts[6], counts[7]]) as usize;
    let mut at = 12;
    for _ in 0..questions {
        let Some((_, next)) = read_name(packet, at) else {
            return out;
        };
        at = next + 4;
    }
    for _ in 0..answers + extra {
        let Some((name, next)) = read_name(packet, at) else {
            return out;
        };
        let Some(header) = packet.get(next..next + 10) else {
            return out;
        };
        let rtype = u16::from_be_bytes([header[0], header[1]]);
        let class = u16::from_be_bytes([header[2], header[3]]);
        let ttl = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let len = u16::from_be_bytes([header[8], header[9]]) as usize;
        let start = next + 10;
        let Some(data) = packet.get(start..start + len) else {
            return out;
        };
        // Only the internet class carries these records.
        let wanted = matches!(rtype, TYPE_PTR | TYPE_SRV | TYPE_TXT | TYPE_A);
        if class & 0x7fff == CLASS_IN && ttl > 0 && wanted {
            out.push(Record {
                name,
                rtype,
                data,
                rdata_start: start,
            });
        }
        at = start + len;
    }
    out
}

/// Folds a packet's records into what is known about each receiver.
fn absorb(packet: &[u8], entries: &mut HashMap<String, Entry>) {
    let now = Instant::now();
    let all = records(packet);
    let mut addrs: HashMap<String, Ipv4Addr> = HashMap::new();
    for record in &all {
        if record.rtype == TYPE_A && record.data.len() == 4 {
            let ip = Ipv4Addr::new(
                record.data[0],
                record.data[1],
                record.data[2],
                record.data[3],
            );
            addrs.insert(record.name.to_ascii_lowercase(), ip);
        }
    }
    for record in &all {
        match record.rtype {
            TYPE_PTR => {
                // `_googlecast._tcp.local` points at an instance; its own
                // SRV and TXT come under the instance's name.
                if !record.name.eq_ignore_ascii_case(SERVICE_TYPE) {
                    continue;
                }
                let full = packet;
                let Some((instance, _)) = read_name(full, record.rdata_start) else {
                    continue;
                };
                let entry = entries.entry(instance.to_ascii_lowercase()).or_default();
                entry.name.get_or_insert(pretty_name(&instance));
                entry.seen = Some(now);
            }
            TYPE_SRV => {
                if record.data.len() < 7 {
                    continue;
                }
                let port = u16::from_be_bytes([record.data[4], record.data[5]]);
                let Some((target, _)) = read_name(packet, record.rdata_start + 6) else {
                    continue;
                };
                let entry = entries.entry(record.name.to_ascii_lowercase()).or_default();
                entry.port = Some(port);
                entry.host = Some(target.to_ascii_lowercase());
                if let Some(ip) = addrs.get(&target.to_ascii_lowercase()) {
                    entry.addr = Some(*ip);
                }
                entry.seen = Some(now);
            }
            TYPE_TXT => {
                let entry = entries.entry(record.name.to_ascii_lowercase()).or_default();
                for (key, value) in txt_pairs(record.data) {
                    match key.as_str() {
                        "id" => entry.id = Some(value),
                        "md" => entry.model = Some(value),
                        "fn" => {
                            entry.name = Some(value);
                        }
                        _ => {}
                    }
                }
                entry.seen = Some(now);
            }
            _ => {}
        }
    }
    // A host's address may come after its SRV record in the same packet.
    for record in &all {
        if record.rtype != TYPE_A {
            continue;
        }
        let Some(ip) = addrs.get(&record.name.to_ascii_lowercase()) else {
            continue;
        };
        for entry in entries.values_mut() {
            if entry.host.as_deref() == Some(record.name.to_ascii_lowercase().as_str()) {
                entry.addr = Some(*ip);
                entry.seen = Some(now);
            }
        }
    }
}

/// `Chromecast-Ultra-1234._googlecast._tcp.local` as a person reads it.
fn pretty_name(instance: &str) -> String {
    match instance.strip_suffix(SERVICE_SUFFIX) {
        Some(name) if !name.is_empty() => name.replace('\\', ""),
        _ => instance.to_owned(),
    }
}

/// A TXT record's `key=value` strings.
fn txt_pairs(data: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let len = data[at] as usize;
        let end = (at + 1 + len).min(data.len());
        let text = &data[at + 1..end];
        if let Ok(text) = std::str::from_utf8(text) {
            let (key, value) = text.split_once('=').unwrap_or((text, ""));
            out.push((key.to_ascii_lowercase(), value.to_owned()));
        }
        at += 1 + len;
    }
    out
}

/// Whether a packet is a response about Cast receivers at all.
#[cfg(test)]
fn is_cast_answer(packet: &[u8]) -> bool {
    records(packet)
        .iter()
        .any(|record| record.name.eq_ignore_ascii_case(SERVICE_TYPE))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a packet with one PTR, SRV, TXT and A record, as a Chromecast's
    /// answer carries.
    fn sample_answer() -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&0u16.to_be_bytes());
        p.extend_from_slice(&0x8400u16.to_be_bytes()); // response, authoritative
        p.extend_from_slice(&0u16.to_be_bytes()); // no questions
        p.extend_from_slice(&4u16.to_be_bytes()); // four answers
        p.extend_from_slice(&[0, 0, 0, 0]);

        let instance = "Chromecast-Ultra-1234._googlecast._tcp.local";
        let host = "chromecast-ultra-1234.local";

        // PTR
        write_name(&mut p, SERVICE_TYPE);
        p.extend_from_slice(&TYPE_PTR.to_be_bytes());
        p.extend_from_slice(&CLASS_IN.to_be_bytes());
        p.extend_from_slice(&120u32.to_be_bytes());
        let len_at = p.len();
        p.extend_from_slice(&0u16.to_be_bytes());
        let rdata = p.len();
        write_name(&mut p, instance);
        let len = (p.len() - rdata) as u16;
        p[len_at..len_at + 2].copy_from_slice(&len.to_be_bytes());

        // SRV -> host:8009
        write_name(&mut p, instance);
        p.extend_from_slice(&TYPE_SRV.to_be_bytes());
        p.extend_from_slice(&CLASS_IN.to_be_bytes());
        p.extend_from_slice(&120u32.to_be_bytes());
        let len_at = p.len();
        p.extend_from_slice(&0u16.to_be_bytes());
        let rdata = p.len();
        p.extend_from_slice(&[0, 0, 0, 0]);
        p.extend_from_slice(&8009u16.to_be_bytes());
        write_name(&mut p, host);
        let len = (p.len() - rdata) as u16;
        p[len_at..len_at + 2].copy_from_slice(&len.to_be_bytes());

        // TXT: id, md, fn
        write_name(&mut p, instance);
        p.extend_from_slice(&TYPE_TXT.to_be_bytes());
        p.extend_from_slice(&CLASS_IN.to_be_bytes());
        p.extend_from_slice(&120u32.to_be_bytes());
        let mut txt = Vec::new();
        for pair in ["id=abc123", "md=Chromecast Ultra", "fn=Living Room"] {
            txt.push(pair.len() as u8);
            txt.extend_from_slice(pair.as_bytes());
        }
        p.extend_from_slice(&(txt.len() as u16).to_be_bytes());
        p.extend_from_slice(&txt);

        // A: host -> 192.168.1.50
        write_name(&mut p, host);
        p.extend_from_slice(&TYPE_A.to_be_bytes());
        p.extend_from_slice(&CLASS_IN.to_be_bytes());
        p.extend_from_slice(&120u32.to_be_bytes());
        p.extend_from_slice(&4u16.to_be_bytes());
        p.extend_from_slice(&[192, 168, 1, 50]);
        p
    }

    #[test]
    fn reads_a_receivers_answer_into_a_device() {
        let packet = sample_answer();
        assert!(is_cast_answer(&packet));
        let mut entries = HashMap::new();
        absorb(&packet, &mut entries);
        let devices: Vec<CastDevice> = entries.values().filter_map(Entry::device).collect();
        assert_eq!(devices.len(), 1);
        let device = &devices[0];
        assert_eq!(device.name, "Living Room");
        assert_eq!(device.id, "abc123");
        assert_eq!(device.model.as_deref(), Some("Chromecast Ultra"));
        assert_eq!(device.addr, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)));
        assert_eq!(device.port, 8009);
    }

    #[test]
    fn a_pointer_inside_a_name_is_followed() {
        // `a.b` at 0 (five bytes with its terminator), then a pointer to it.
        let mut packet = Vec::new();
        write_name(&mut packet, "a.b");
        let pointer_at = packet.len();
        packet.extend_from_slice(&[0xc0, 0x00]);
        let (name, next) = read_name(&packet, pointer_at).unwrap();
        assert_eq!(name, "a.b");
        // The name ends after the pointer, not after what it points at.
        assert_eq!(next, pointer_at + 2);
    }

    #[test]
    fn only_local_addresses_make_a_device() {
        assert!(is_local_ip("192.168.1.4".parse().unwrap()));
        assert!(is_local_ip("10.0.0.9".parse().unwrap()));
        assert!(is_local_ip("169.254.3.2".parse().unwrap()));
        assert!(!is_local_ip("8.8.8.8".parse().unwrap()));
        assert!(is_local_ip("fe80::1".parse().unwrap()));
        assert!(is_local_ip("fd00::1".parse().unwrap()));
        assert!(!is_local_ip("2001:4860::1".parse().unwrap()));
    }

    #[test]
    fn names_lose_their_service_suffix_for_reading() {
        assert_eq!(
            pretty_name("Chromecast-Ultra-1234._googlecast._tcp.local"),
            "Chromecast-Ultra-1234"
        );
        assert_eq!(pretty_name("odd"), "odd");
    }

    #[test]
    fn txt_records_are_key_and_value() {
        let mut txt = Vec::new();
        for pair in ["id=abc", "fn=Kitchen TV", "flag"] {
            txt.push(pair.len() as u8);
            txt.extend_from_slice(pair.as_bytes());
        }
        let pairs = txt_pairs(&txt);
        assert_eq!(
            pairs,
            vec![
                ("id".to_owned(), "abc".to_owned()),
                ("fn".to_owned(), "Kitchen TV".to_owned()),
                ("flag".to_owned(), String::new()),
            ]
        );
    }
}
