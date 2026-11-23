use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    time::Instant,
};

use serde::Serialize;

use super::{Issue, IssueCode, IssueTally, utc_now};

const TABLE_BYTES: u64 = 1_048_576;
const ROW_LIMIT: usize = 1_024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Source {
    Tcp4,
    Tcp6,
    Udp4,
    Udp6,
    Processes,
}

impl Source {
    fn socket_file(self) -> &'static str {
        match self {
            Self::Tcp4 => "tcp",
            Self::Tcp6 => "tcp6",
            Self::Udp4 => "udp",
            Self::Udp6 => "udp6",
            Self::Processes => unreachable!("processes have no socket table"),
        }
    }

    fn is_tcp(self) -> bool {
        matches!(self, Self::Tcp4 | Self::Tcp6)
    }

    fn is_ipv6(self) -> bool {
        matches!(self, Self::Tcp6 | Self::Udp6)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Coverage {
    Complete,
    Partial,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Table {
    pub(super) source: Source,
    pub(super) status: Coverage,
    pub(super) observed_count: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum AddressFamily {
    Ipv4,
    Ipv6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum OwnerScope {
    Mine,
    Other,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Listener {
    pub(super) id: String,
    #[serde(serialize_with = "serialize_inode")]
    pub(super) inode: Option<u64>,
    pub(super) protocol: Protocol,
    pub(super) address_family: AddressFamily,
    pub(super) local_address: IpAddr,
    pub(super) local_port: u16,
    pub(super) is_wildcard: bool,
    pub(super) owner_uid: Option<u32>,
    pub(super) owner_scope: OwnerScope,
    pub(super) owner_issue: Option<IssueCode>,
    pub(super) socket_identity_issue: Option<IssueCode>,
}

fn serialize_inode<S: serde::Serializer>(
    inode: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    inode.map(|value| value.to_string()).serialize(serializer)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListenerSnapshot {
    pub(super) sampled_at: String,
    pub(super) tables: [Table; 4],
    pub(super) listeners: Vec<Listener>,
    pub(super) issues: Vec<Issue>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListenerCounts {
    sampled_at: String,
    tables: [Table; 4],
    issues: Vec<Issue>,
}

impl ListenerSnapshot {
    pub(super) fn counts(&self) -> ListenerCounts {
        ListenerCounts {
            sampled_at: self.sampled_at.clone(),
            tables: self.tables.clone(),
            issues: self.issues.clone(),
        }
    }
}

pub(super) fn read(
    root: &Path,
    deadline: Instant,
) -> Result<ListenerSnapshot, time::error::Format> {
    let mut listeners = Vec::new();
    let mut issues = Vec::new();
    let sources = [Source::Tcp4, Source::Tcp6, Source::Udp4, Source::Udp6];
    let tables = sources.map(|source| {
        let mut tally = IssueTally::default();
        let before = listeners.len();
        let result = if Instant::now() >= deadline {
            Err(IssueCode::Timeout)
        } else {
            File::open(root.join("net").join(source.socket_file()))
                .map_err(IssueCode::from_io)
                .and_then(|file| {
                    read_table(
                        BufReader::new(file.take(TABLE_BYTES + 1)),
                        source,
                        deadline,
                        &mut listeners,
                        &mut tally,
                    )
                })
        };
        let status = match result {
            Err(code) => {
                tally.add(code);
                if listeners.len() == before {
                    Coverage::Unavailable
                } else {
                    Coverage::Partial
                }
            }
            Ok(()) if tally.is_empty() => Coverage::Complete,
            Ok(()) => Coverage::Partial,
        };
        issues.extend(tally.into_issues(source));
        Table {
            source,
            status,
            observed_count: (status != Coverage::Unavailable).then(|| listeners.len() - before),
        }
    });
    listeners.sort_unstable_by(|left, right| {
        (left.protocol, left.local_port, left.local_address, &left.id).cmp(&(
            right.protocol,
            right.local_port,
            right.local_address,
            &right.id,
        ))
    });
    Ok(ListenerSnapshot {
        sampled_at: utc_now()?,
        tables,
        listeners,
        issues,
    })
}

fn read_table(
    mut reader: impl BufRead,
    source: Source,
    deadline: Instant,
    listeners: &mut Vec<Listener>,
    issues: &mut IssueTally,
) -> Result<(), IssueCode> {
    let mut line = Vec::new();
    let mut consumed = read_line(&mut reader, &mut line)?;
    if consumed as u64 > TABLE_BYTES {
        return Err(IssueCode::LimitReached);
    }
    let header = line
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .take(4)
        .collect::<Vec<_>>();
    match header.as_slice() {
        [
            b"sl",
            b"local_address",
            b"rem_address" | b"remote_address",
            b"st",
        ] => {}
        _ => return Err(IssueCode::MalformedData),
    }

    let mut ordinal = 0;
    loop {
        if Instant::now() >= deadline {
            return Err(IssueCode::Timeout);
        }
        line.clear();
        let size = read_line(&mut reader, &mut line)?;
        if size == 0 {
            return Ok(());
        }
        consumed += size;
        if consumed as u64 > TABLE_BYTES {
            return Err(IssueCode::LimitReached);
        }
        ordinal += 1;
        match parse_row(&line, source, ordinal) {
            Ok(None) => {}
            Ok(Some(row)) if listeners.len() < ROW_LIMIT => listeners.push(row),
            Ok(Some(_)) => issues.add(IssueCode::LimitReached),
            Err(code) => issues.add(code),
        }
    }
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<usize, IssueCode> {
    reader.read_until(b'\n', line).map_err(IssueCode::from_io)
}

fn parse_row(raw: &[u8], source: Source, ordinal: usize) -> Result<Option<Listener>, IssueCode> {
    let line = std::str::from_utf8(raw).map_err(|_| IssueCode::MalformedData)?;
    let mut fields = line.split_ascii_whitespace();
    let [Some(_), Some(local), Some(remote), Some(state)] = std::array::from_fn(|_| fields.next())
    else {
        return Err(IssueCode::MalformedData);
    };
    let state = hex::<2, u8>(state, u8::from_str_radix).ok_or(IssueCode::MalformedData)?;
    if source.is_tcp() && state != 0x0A || !source.is_tcp() && state != 0x07 {
        return Ok(None);
    }
    if !source.is_tcp() {
        let (remote_address, remote_port) =
            endpoint(remote, source.is_ipv6()).ok_or(IssueCode::MalformedData)?;
        if !remote_address.is_unspecified() || remote_port != 0 {
            return Ok(None);
        }
    }
    let (local_address, local_port) = endpoint(local, source.is_ipv6())
        .filter(|(_, port)| *port != 0)
        .ok_or(IssueCode::MalformedData)?;
    let owner_uid = fields.nth(3).and_then(|field| decimal(field.as_bytes()));
    let owner_scope = match owner_uid {
        Some(uid) if uid == rustix::process::geteuid().as_raw() => OwnerScope::Mine,
        Some(_) => OwnerScope::Other,
        None => OwnerScope::Unknown,
    };
    let inode: Option<u64> = fields
        .nth(1)
        .and_then(|field| decimal(field.as_bytes()))
        .filter(|inode| *inode != 0);
    // Include the endpoint in the join key. Rebinding a port with a new
    // socket changes the key, even when the listener address stays the same.
    let id = match inode {
        Some(inode) => format!(
            "{}:{inode}:{local_address}:{local_port}",
            source.socket_file()
        ),
        None => format!("{}:unknown:{ordinal}", source.socket_file()),
    };
    Ok(Some(Listener {
        id,
        inode,
        protocol: if source.is_tcp() {
            Protocol::Tcp
        } else {
            Protocol::Udp
        },
        address_family: if source.is_ipv6() {
            AddressFamily::Ipv6
        } else {
            AddressFamily::Ipv4
        },
        local_address,
        local_port,
        is_wildcard: local_address.is_unspecified(),
        owner_uid,
        owner_scope,
        owner_issue: owner_uid.is_none().then_some(IssueCode::MalformedData),
        socket_identity_issue: inode
            .is_none()
            .then_some(IssueCode::SocketIdentityUnavailable),
    }))
}

fn endpoint(text: &str, ipv6: bool) -> Option<(IpAddr, u16)> {
    let (address, port) = text.split_once(':')?;
    let port = hex::<4, u16>(port, u16::from_str_radix)?;
    if ipv6 && address.len() == 32 && address.is_ascii() {
        let mut octets = [0u8; 16];
        for (start, chunk) in octets.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            // procfs writes native-endian u32 words for both address families.
            let word = hex::<8, u32>(&address[start * 8..start * 8 + 8], u32::from_str_radix)?;
            *chunk = word.to_ne_bytes();
        }
        Some((Ipv6Addr::from(octets).into(), port))
    } else if !ipv6 {
        let word = hex::<8, u32>(address, u32::from_str_radix)?;
        Some((Ipv4Addr::from(word.to_ne_bytes()).into(), port))
    } else {
        None
    }
}

fn hex<const N: usize, T>(
    text: &str,
    parse: fn(&str, u32) -> Result<T, std::num::ParseIntError>,
) -> Option<T> {
    (text.len() == N && text.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| parse(text, 16).ok())
        .flatten()
}

pub(super) fn decimal<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

pub(super) fn open_error(error: rustix::io::Errno) -> IssueCode {
    IssueCode::from_io(io::Error::from(error))
}
