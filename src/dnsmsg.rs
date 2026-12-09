//! DNS message helpers on top of `hickory-proto`.

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::opt::{ClientSubnet, EdnsOption};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub fn parse(wire: &[u8]) -> Result<Message, String> {
    Message::from_vec(wire).map_err(|e| format!("dns parse: {e}"))
}

pub fn encode(msg: &Message) -> Result<Vec<u8>, String> {
    msg.to_vec().map_err(|e| format!("dns encode: {e}"))
}

pub fn first_question(msg: &Message) -> Option<(Name, RecordType)> {
    msg.queries().first().map(|q| (q.name().clone(), q.query_type()))
}

/// Largest UDP payload the peer said it can take (RFC 6891: no OPT record
/// means 512). Clamped to our own 4 KiB send ceiling so we never emit an
/// oversized datagram that the network layer has to fragment.
pub fn udp_payload_limit(req: &Message) -> usize {
    (req.max_payload() as usize).clamp(512, 4096)
}

/// Encode a reply for UDP, shrinking it to `limit` bytes and setting TC=1.
///
/// Without this, a big answer (DNSSEC, many records) is sent as one oversized
/// datagram, gets fragmented or dropped, and the client just times out — it
/// never learns it should retry over TCP. Records are dropped from the least
/// important section first (additional → authority → answer), which is what
/// hickory-server does.
pub fn encode_truncated(mut msg: Message, limit: usize) -> Vec<u8> {
    let mut wire = encode(&msg).unwrap_or_default();
    if wire.len() <= limit {
        return wire;
    }
    msg.set_truncated(true);
    while msg.additionals_mut().pop().is_some() {
        wire = encode(&msg).unwrap_or_default();
        if wire.len() <= limit {
            return wire;
        }
    }
    while msg.name_servers_mut().pop().is_some() {
        wire = encode(&msg).unwrap_or_default();
        if wire.len() <= limit {
            return wire;
        }
    }
    while msg.answers_mut().pop().is_some() {
        wire = encode(&msg).unwrap_or_default();
        if wire.len() <= limit {
            return wire;
        }
    }
    // Even an empty answer does not fit — return the bare header with TC=1.
    wire
}

/// Lowercase ASCII form without the trailing dot, as used by the rule engine.
pub fn normalize(name: &Name) -> String {
    normalize_str(&name.to_ascii())
}

/// The same normalization for a name that arrived as plain text — the debug
/// endpoint receives a raw query string, not a parsed [`Name`].
pub fn normalize_str(s: &str) -> String {
    s.trim_end_matches('.').to_ascii_lowercase()
}

pub fn empty_reply(req: &Message, rcode: ResponseCode) -> Message {
    let mut m = Message::new();
    m.set_id(req.id());
    m.set_message_type(MessageType::Response);
    m.set_op_code(OpCode::Query);
    m.set_recursion_desired(req.recursion_desired());
    m.set_recursion_available(true);
    m.set_response_code(rcode);
    for q in req.queries() {
        m.add_query(q.clone());
    }
    m
}

pub fn nodata(req: &Message) -> Message {
    empty_reply(req, ResponseCode::NoError)
}

pub fn nxdomain(req: &Message) -> Message {
    empty_reply(req, ResponseCode::NXDomain)
}

pub fn servfail(req: &Message) -> Message {
    empty_reply(req, ResponseCode::ServFail)
}

/// Drop CNAME (and other non-answer) records, keeping only records of `qtype`.
/// Mirrors mosdns `cname_remover`.
///
/// Dropping the CNAME chain leaves the surviving records owned by the *final*
/// name of that chain (e.g. querying `appinn.com` yields `cn.appinn.com A ...`).
/// Resolvers treat such a record as unrelated to the question and discard it, so
/// the records must be re-pointed at the queried name.
pub fn strip_cname(msg: &mut Message, qtype: RecordType) {
    let qname = msg.queries().first().map(|q| q.name().clone());
    let mut kept: Vec<Record> = msg
        .answers()
        .iter()
        .filter(|r| r.record_type() == qtype || r.record_type() == RecordType::RRSIG)
        .cloned()
        .collect();
    if let Some(qn) = qname {
        for r in kept.iter_mut() {
            if r.name() != &qn {
                r.set_name(qn.clone());
            }
        }
    }
    *msg.answers_mut() = kept;
}

/// Rewrite every TTL the client will act on.
///
/// The authority section matters as much as the answer section for negative
/// answers: a client caches NXDOMAIN / NODATA for `min(SOA TTL, SOA MINIMUM)`
/// (RFC 2308 §5), and it reads that from the SOA we hand back. Rewriting only
/// the answers left every cached negative reply advertising its original SOA
/// TTL, so the client could keep a name dead long after this cache had already
/// revalidated it.
pub fn set_ttl_all(msg: &mut Message, ttl: u32) {
    for r in msg.answers_mut().iter_mut() {
        r.set_ttl(ttl);
    }
    for r in msg.name_servers_mut().iter_mut() {
        r.set_ttl(ttl);
    }
}

pub fn a_records(msg: &Message) -> Vec<Ipv4Addr> {
    msg.answers()
        .iter()
        .filter_map(|r| match r.data() {
            Some(RData::A(a)) => Some(a.0),
            _ => None,
        })
        .collect()
}

pub fn aaaa_records(msg: &Message) -> Vec<Ipv6Addr> {
    msg.answers()
        .iter()
        .filter_map(|r| match r.data() {
            Some(RData::AAAA(a)) => Some(a.0),
            _ => None,
        })
        .collect()
}

/// Smallest TTL among answers (0 when there is no answer).
pub fn min_ttl(msg: &Message) -> u32 {
    msg.answers().iter().map(|r| r.ttl()).min().unwrap_or(0)
}

/// Fallback lifetime for a negative answer that carries no SOA to copy from.
const NEG_DEFAULT_TTL: u32 = 30;
/// Ceiling for a negative answer. RFC 2308 lets the SOA MINIMUM speak, but a
/// zone that advertises an hour of negative caching would keep a transient
/// "no such name" alive long after the operator fixed the record.
const NEG_MAX_TTL: u32 = 300;

/// TTL to store in the cache, including negative answers.
///
/// `min_ttl` is 0 when the answer section is empty (NXDOMAIN / NODATA). Feeding
/// that straight into `Cache::insert` — which floors at 1 s — used to put every
/// negative answer one second from expiry, i.e. permanently inside the 3-day
/// stale-while-revalidate window. Copy the SOA MINIMUM instead, which is what
/// RFC 2308 tells a resolver to do.
pub fn cache_ttl(msg: &Message) -> u32 {
    let t = min_ttl(msg);
    if t > 0 {
        return t;
    }
    // RFC 2308 §5: a negative answer is cacheable for `min(SOA.MINIMUM, SOA
    // TTL)`. Taking only MINIMUM ignored the record's own TTL, which is the
    // tighter bound for zones that publish a large MINIMUM but a short TTL.
    let soa = msg.name_servers().iter().find_map(|r| match r.data() {
        Some(RData::SOA(s)) => Some(s.minimum().min(r.ttl())),
        _ => None,
    });
    soa.unwrap_or(NEG_DEFAULT_TTL).clamp(5, NEG_MAX_TTL)
}

/// Does this response carry an answer the resolver may trust and remember?
///
/// `SERVFAIL` / `REFUSED` / `FORMERR` / `NOTIMP` are syntactically valid DNS
/// messages that mean "the server could not do this". Treating them as success
/// is how a 5 ms `SERVFAIL` from one racer wins a concurrent race, gets cached,
/// and — worse — gets written into the 7-day `nov4`/`nov6` learned lists as
/// "this name has no address".
pub fn usable(msg: &Message) -> bool {
    matches!(
        msg.response_code(),
        ResponseCode::NoError | ResponseCode::NXDomain
    )
}

pub fn add_ecs(msg: &mut Message, ip: IpAddr) {
    let (addr, prefix) = match ip {
        IpAddr::V4(_) => (ip, 24u8),
        IpAddr::V6(_) => (ip, 56u8),
    };
    let edns = msg.extensions_mut().get_or_insert_with(Default::default);
    edns.options_mut()
        .insert(EdnsOption::Subnet(ClientSubnet::new(addr, prefix, 0)));
}

pub fn response_for_hosts(req: &Message, name: &Name, qtype: RecordType, ips: &[IpAddr]) -> Message {
    let mut m = empty_reply(req, ResponseCode::NoError);
    for ip in ips {
        match (qtype, ip) {
            (RecordType::A, IpAddr::V4(v4)) => {
                m.add_answer(Record::from_rdata(
                    name.clone(),
                    60,
                    RData::A(hickory_proto::rr::rdata::A(*v4)),
                ));
            }
            (RecordType::AAAA, IpAddr::V6(v6)) => {
                m.add_answer(Record::from_rdata(
                    name.clone(),
                    60,
                    RData::AAAA(hickory_proto::rr::rdata::AAAA(*v6)),
                ));
            }
            _ => {}
        }
    }
    m
}

pub fn qtype_name(rt: RecordType) -> &'static str {
    match rt {
        RecordType::A => "A",
        RecordType::AAAA => "AAAA",
        RecordType::HTTPS => "HTTPS",
        RecordType::PTR => "PTR",
        RecordType::SOA => "SOA",
        RecordType::CNAME => "CNAME",
        RecordType::TXT => "TXT",
        RecordType::MX => "MX",
        RecordType::NS => "NS",
        RecordType::SRV => "SRV",
        RecordType::CAA => "CAA",
        _ => "OTHER",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::op::{Edns, MessageType, Query};
    use hickory_proto::rr::rdata::{A, SOA};

    fn reply_with(n: usize) -> Message {
        let name = Name::from_ascii("example.com.").unwrap();
        let mut m = Message::new();
        m.set_id(7);
        m.set_message_type(MessageType::Response);
        m.add_query(Query::query(name.clone(), RecordType::A));
        for i in 0..n {
            m.add_answer(Record::from_rdata(
                name.clone(),
                60,
                RData::A(A(Ipv4Addr::new(10, 0, (i / 256) as u8, (i % 256) as u8))),
            ));
        }
        m
    }

    /// NXDOMAIN / NODATA: empty answer section, one SOA in the authority
    /// section — the shape every negative reply from a real zone has.
    fn negative_with_soa(soa_ttl: u32, minimum: u32) -> Message {
        let name = Name::from_ascii("gone.example.").unwrap();
        let mut m = Message::new();
        m.set_id(9);
        m.set_message_type(MessageType::Response);
        m.set_response_code(ResponseCode::NXDomain);
        m.add_query(Query::query(name.clone(), RecordType::A));
        let soa = SOA::new(
            Name::from_ascii("ns.example.").unwrap(),
            Name::from_ascii("hostmaster.example.").unwrap(),
            1,
            7200,
            900,
            1_209_600,
            minimum,
        );
        m.add_name_server(Record::from_rdata(name, soa_ttl, RData::SOA(soa)));
        m
    }

    /// RFC 2308 §5 says `min(SOA.MINIMUM, SOA TTL)`, not "MINIMUM, always".
    #[test]
    fn negative_ttl_takes_the_tighter_of_soa_ttl_and_minimum() {
        // Generous MINIMUM but a short record TTL: the TTL is the real bound.
        assert_eq!(cache_ttl(&negative_with_soa(60, 3600)), 60);
        // The ordinary case: MINIMUM is the tighter one.
        assert_eq!(cache_ttl(&negative_with_soa(3600, 120)), 120);
        // Both huge: the local ceiling still applies.
        assert_eq!(cache_ttl(&negative_with_soa(86_400, 86_400)), NEG_MAX_TTL);
    }

    /// The client reads its negative-cache lifetime off the SOA we return, so
    /// a hit that only rewrites the (empty) answer section tells it nothing.
    #[test]
    fn set_ttl_all_rewrites_the_authority_soa() {
        let mut m = negative_with_soa(3600, 3600);
        set_ttl_all(&mut m, 5);
        assert_eq!(m.name_servers()[0].ttl(), 5);
    }

    #[test]
    fn small_replies_are_sent_untouched() {
        let wire = encode_truncated(reply_with(3), 512);
        let back = parse(&wire).unwrap();
        assert!(!back.truncated());
        assert_eq!(back.answers().len(), 3);
    }

    #[test]
    fn oversized_replies_get_truncated_with_the_tc_bit() {
        // 200 A records ≈ 3.4 KB: far beyond the 512-byte default.
        let wire = encode_truncated(reply_with(200), 512);
        assert!(wire.len() <= 512, "still {} bytes", wire.len());
        let back = parse(&wire).unwrap();
        assert!(back.truncated(), "TC=1 so the client retries over TCP");
        // Something has to survive: the question itself.
        assert_eq!(back.queries().len(), 1);
        assert!(back.answers().len() < 200);
    }

    #[test]
    fn payload_limit_follows_the_edns_bufsize() {
        let mut m = reply_with(1);
        assert_eq!(udp_payload_limit(&m), 512, "no OPT record means 512");
        let mut e = Edns::new();
        e.set_max_payload(1232);
        m.extensions_mut().replace(e);
        assert_eq!(udp_payload_limit(&m), 1232);
        // Never below 512, never above our own ceiling.
        let mut e = Edns::new();
        e.set_max_payload(65535);
        m.extensions_mut().replace(e);
        assert_eq!(udp_payload_limit(&m), 4096);
    }
}
