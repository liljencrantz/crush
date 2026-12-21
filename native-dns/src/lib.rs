//! Shared code of the `native-dns` binaries: `$dns.query` (`native-dns-query`),
//! `$dns.query_reverse` (`native-dns-query_reverse`) and `$dns.query`'s helper
//! (`native-dns-helper`, installed as `dns.helper`).
//!
//! Formerly builtins in crush's own `src/builtins/dns.rs`; moved out so crush itself no
//! longer links `trust-dns-client`. The behaviour is unchanged: CNAME following with a
//! hop limit, TCP/UDP, the nameserver default from `/etc/resolv.conf`, and timeouts. The
//! one difference in shape is that a query is run to completion before anything is
//! written, and its rows then sent as one stream: an answer is a handful of rows, and
//! doing it this way keeps every failure (including a too-long CNAME chain) a clean,
//! structured error response.

use chrono::Duration;
use crush_lang::data::table::{ColumnType, Row};
use crush_lang::errors::{CrushResult, command_error, data_error, to_crush_error};
use crush_lang::helper::protocol::{HelperArgument, Knowledge};
use crush_lang::pipe::streams;
use crush_lang::signature::text::Text;
use crush_lang::serialization::{
    PUP_SUPPORTED_LIVE_VERSIONS, negotiate_as_responder, read_native_request,
    serialize_native_response_value, write_native_response,
};
use crush_lang::state::scope::Scope;
use crush_lang::value::{Value, ValueType};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use trust_dns_client::client::{Client, ClientConnection, SyncClient};
use trust_dns_client::rr::{DNSClass, Name, RData, Record, RecordType};
use trust_dns_client::tcp::TcpClientConnection;
use trust_dns_client::udp::UdpClientConnection;

/// Converts a third-party error into a `CrushResult` error with a stable type label,
/// like crush's own `ToCrushError` (which lives in the `crush` crate, not `crush-lang`).
trait ToCrushError<T> {
    fn to_crush(self, type_name: &'static str) -> CrushResult<T>;
}

impl<T, E: std::fmt::Display> ToCrushError<T> for Result<T, E> {
    fn to_crush(self, type_name: &'static str) -> CrushResult<T> {
        self.map_err(|e| to_crush_error(type_name, e.to_string()))
    }
}

pub static A_STREAM_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("target", ValueType::String, "the IP address the record resolves to."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

pub static MX_STREAM_OUTPUT_TYPE: [ColumnType; 3] = [
    ColumnType::new("target", ValueType::String, "the hostname of the mail server."),
    ColumnType::new("preference", ValueType::Integer, "the mail server's preference; lower values are tried first."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

pub static SOA_STREAM_OUTPUT_TYPE: [ColumnType; 7] = [
    ColumnType::new("mname", ValueType::String, "the hostname of the zone's primary name server."),
    ColumnType::new("rname", ValueType::String, "the email address of the zone's administrator, with the first `.` in place of `@`."),
    ColumnType::new("serial", ValueType::Integer, "the zone file's serial number, incremented on every change."),
    ColumnType::new("refresh", ValueType::Duration, "how often secondary name servers should check for zone updates."),
    ColumnType::new("retry", ValueType::Duration, "how long a secondary name server should wait before retrying a failed zone transfer."),
    ColumnType::new("expire", ValueType::Duration, "how long a secondary name server may keep serving stale data before it must stop."),
    ColumnType::new("ttl", ValueType::Duration, "the minimum time other name servers may cache a negative (non-existence) answer for this zone."),
];

pub static SRV_STREAM_OUTPUT_TYPE: [ColumnType; 5] = [
    ColumnType::new("target", ValueType::String, "the hostname providing the service."),
    ColumnType::new("priority", ValueType::Integer, "the target's priority; lower values are tried first."),
    ColumnType::new("weight", ValueType::Integer, "the relative weight for targets sharing the same priority."),
    ColumnType::new("port", ValueType::Integer, "the port the service is available on."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

pub static TXT_STREAM_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("text", ValueType::Binary, "the record's raw text data."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

/// How many CNAME hops `query_internal` will follow before giving up. A nameserver
/// (malicious, compromised, or spoofed -- plain UDP DNS has no cryptographic
/// integrity) could otherwise return a CNAME chain that cycles back on itself,
/// causing unbounded recursion with a fresh network round trip at every hop.
const MAX_CNAME_DEPTH: u32 = 8;

fn unknown_record_type<T>(record_type: &str) -> CrushResult<T> {
    command_error(format!(
        "Unknown DNS record type {}. Expected one of A, AAAA, CNAME, MX, NS, PTR, SOA, SRV, TXT.",
        record_type
    ))
}

/// The columns `$dns.query` emits for `record_type`, in the ordinary case.
pub fn record_columns(record_type: &str) -> CrushResult<&'static [ColumnType]> {
    match record_type {
        "A" | "AAAA" | "NS" | "PTR" | "CNAME" => Ok(&A_STREAM_OUTPUT_TYPE),
        "MX" => Ok(&MX_STREAM_OUTPUT_TYPE),
        "SOA" => Ok(&SOA_STREAM_OUTPUT_TYPE),
        "SRV" => Ok(&SRV_STREAM_OUTPUT_TYPE),
        "TXT" => Ok(&TXT_STREAM_OUTPUT_TYPE),
        _ => unknown_record_type(record_type),
    }
}

/// The helper's answer to an `output` request for `$dns.query`: its real output type,
/// which depends entirely on `record_type`. `record_type` can be given either by name
/// or positionally (`$dns.query NAME RECORD_TYPE`), so both are checked. Unnamed
/// arguments fill the parameters not given by name, in declaration order, the way
/// crush binds them (`bind_native_arguments`): `record_type` is the second unnamed
/// argument, or the first if `name` was given by name. When `record_type` is absent it is the
/// default, `A`, so the `A` columns are answered explicitly. When it is given but its
/// value isn't known yet, this returns `$empty`, falling back to `query.signature`'s
/// static output, which is unknown -- as the old builtin's was in that case. (Without
/// the helper at all the output is unknown too, so a valid script never fails its
/// check just because the helper is missing.)
///
/// One thing this can never predict: if the response's first answer is itself a `CNAME`
/// and `no_follow_cname` is set (or `record_type` is already `CNAME`), the query emits
/// `A_STREAM_OUTPUT_TYPE` regardless of `record_type` -- that depends on the actual DNS
/// response, which doesn't exist yet at this point. This reports the type `$dns.query`
/// produces in the ordinary case.
pub fn query_output_type(arguments: &[HelperArgument]) -> CrushResult<Value> {
    let mut record_type: Option<String> = None;
    let mut unresolved = false;
    let mut positional_index = 0usize;
    // `name` is the only parameter declared before `record_type`. If `record_type` is
    // itself given by name, no unnamed argument binds to it.
    let named = |n: &str| arguments.iter().any(|a| a.name.as_deref() == Some(n));
    let record_type_position = if named("record_type") {
        None
    } else if named("name") {
        Some(0)
    } else {
        Some(1)
    };

    let mut classify = |arg: &HelperArgument| -> CrushResult<()> {
        match &arg.knowledge {
            Knowledge::Value(Value::String(s)) => {
                record_type = Some(s.to_string());
                Ok(())
            }
            Knowledge::Unknown | Knowledge::Type(_) => {
                unresolved = true;
                Ok(())
            }
            Knowledge::Value(_) => command_error("`record_type` must be given a string value"),
        }
    };

    for arg in arguments {
        match &arg.name {
            Some(name) if name == "record_type" => classify(arg)?,
            Some(_) => {}
            None => {
                if Some(positional_index) == record_type_position {
                    classify(arg)?;
                }
                positional_index += 1;
            }
        }
    }

    let record_type = match record_type {
        Some(s) => s,
        None if unresolved => return Ok(Value::Empty),
        None => "A".to_string(),
    };
    let columns = record_columns(&record_type)?;
    Ok(Value::Type(Arc::new(ValueType::table_input_stream(columns))))
}

/// The bound arguments of `$dns.query`, as declared in `query.signature`.
pub struct Query {
    pub name: String,
    pub record_type: String,
    pub tcp: bool,
    pub nameserver: Option<String>,
    pub port: i128,
    pub no_follow_cname: bool,
    pub timeout: Duration,
}

/// The bound arguments of `$dns.query_reverse`, as declared in `query_reverse.signature`.
pub struct QueryReverse {
    pub address: String,
    pub tcp: bool,
    pub nameserver: Option<String>,
    pub port: i128,
    pub timeout: Duration,
}

/// Reads the arguments struct crush sends a native command.
struct Arguments(crush_lang::data::r#struct::Struct);

impl Arguments {
    fn new(arguments: Value) -> CrushResult<Arguments> {
        match arguments {
            Value::Struct(s) => Ok(Arguments(s)),
            _ => command_error("Expected the bound arguments as a struct"),
        }
    }

    fn string(&self, name: &str) -> CrushResult<String> {
        match self.0.get(name) {
            Some(Value::String(s)) => Ok(s.to_string()),
            _ => command_error(format!("Expected a string `{}` argument", name)),
        }
    }

    /// A textual argument: any of `one_of $string $file $binary`, converted to a string the
    /// same way crush's own `Text::as_string` does it. A DNS name or address is text, so
    /// one that isn't valid UTF-8 (a string holding raw bytes, see `\y` in the language
    /// reference) is an error naming the argument rather than something to look up.
    fn text(&self, name: &'static str) -> CrushResult<String> {
        let s = match self.0.get(name) {
            Some(Value::String(s)) => s.to_string(),
            Some(v @ (Value::File(_) | Value::Binary(_))) => Text::from_argument(v, name)?.as_string()?,
            _ => return command_error(format!("Expected a textual `{}` argument", name)),
        };
        if pua_escape::has_raw_bytes(&s) {
            return command_error(format!("Argument `{}`: not valid UTF-8", name));
        }
        Ok(s)
    }

    fn optional_text(&self, name: &'static str) -> CrushResult<Option<String>> {
        match self.0.get(name) {
            Some(Value::Empty) | None => Ok(None),
            Some(_) => Ok(Some(self.text(name)?)),
        }
    }

    fn bool(&self, name: &str) -> CrushResult<bool> {
        match self.0.get(name) {
            Some(Value::Bool(b)) => Ok(b),
            _ => command_error(format!("Expected a boolean `{}` argument", name)),
        }
    }

    fn integer(&self, name: &str) -> CrushResult<i128> {
        match self.0.get(name) {
            Some(Value::Integer(i)) => Ok(i),
            _ => command_error(format!("Expected an integer `{}` argument", name)),
        }
    }

    fn duration(&self, name: &str) -> CrushResult<Duration> {
        match self.0.get(name) {
            Some(Value::Duration(d)) => Ok(d),
            _ => command_error(format!("Expected a duration `{}` argument", name)),
        }
    }
}

impl Query {
    pub fn from_arguments(arguments: Value) -> CrushResult<Query> {
        let args = Arguments::new(arguments)?;
        Ok(Query {
            name: args.text("name")?,
            record_type: args.string("record_type")?,
            tcp: args.bool("tcp")?,
            nameserver: args.optional_text("nameserver")?,
            port: args.integer("port")?,
            no_follow_cname: args.bool("no_follow_cname")?,
            timeout: args.duration("timeout")?,
        })
    }

    fn with_name(self, name: String) -> Self {
        Self { name, ..self }
    }
}

impl QueryReverse {
    pub fn from_arguments(arguments: Value) -> CrushResult<QueryReverse> {
        let args = Arguments::new(arguments)?;
        Ok(QueryReverse {
            address: args.text("address")?,
            tcp: args.bool("tcp")?,
            nameserver: args.optional_text("nameserver")?,
            port: args.integer("port")?,
            timeout: args.duration("timeout")?,
        })
    }
}

fn parse_resolv_conf() -> CrushResult<resolv_conf::Config> {
    let mut buf = Vec::with_capacity(8192);
    let mut f = File::open("/etc/resolv.conf")?;
    f.read_to_end(&mut buf)?;
    resolv_conf::Config::parse(&buf).to_crush("ResolveConfParseError")
}

fn create_address(nameserver: &Option<String>, port: i128) -> CrushResult<SocketAddr> {
    let srv = match nameserver {
        None => parse_resolv_conf()?
            .nameservers
            .first()
            .ok_or("No nameservers configured")?
            .to_string(),
        Some(server) => server.to_string(),
    };
    Ok(format!("{}:{}", srv, port).parse()?)
}

fn std_timeout(timeout: Duration) -> CrushResult<std::time::Duration> {
    Ok(timeout
        .num_nanoseconds()
        .map(|ns| std::time::Duration::from_nanos(ns as u64))
        .ok_or("Out of bounds timeout")?)
}

/// A finished `$dns.query`: the columns of its table and its rows.
pub struct Answer {
    pub columns: &'static [ColumnType],
    pub rows: Vec<Row>,
}

fn perform_query(
    cfg: Query,
    client: SyncClient<impl ClientConnection>,
    query_record_type: RecordType,
    output_signature: &'static [ColumnType],
    process_record_callback: fn(&Record) -> CrushResult<Row>,
    depth: u32,
) -> CrushResult<Answer> {
    let response = client
        .query(
            &Name::from_str(&cfg.name).to_crush("DnsProtoError")?,
            DNSClass::IN,
            query_record_type,
        )
        .to_crush("DnsClientError")?;

    if let Some(answer) = response.answers().first() {
        if let Some(RData::CNAME(cname)) = answer.data() {
            if cfg.no_follow_cname || query_record_type == RecordType::CNAME {
                return Ok(Answer {
                    columns: &A_STREAM_OUTPUT_TYPE,
                    rows: vec![Row::new(vec![
                        Value::from(cname.to_string()),
                        Value::from(Duration::seconds(answer.ttl() as i64)),
                    ])],
                });
            }
            if depth >= MAX_CNAME_DEPTH {
                return data_error(format!(
                    "CNAME chain for `{}` is too long (more than {} hops)",
                    cfg.name, MAX_CNAME_DEPTH,
                ));
            }
            return query_internal(cfg.with_name(cname.to_string()), client, depth + 1);
        }
    }

    Ok(Answer {
        columns: output_signature,
        rows: response
            .answers()
            .iter()
            .map(process_record_callback)
            .collect::<CrushResult<Vec<_>>>()?,
    })
}

fn unexpected<T>(wanted: &str, r: &RData) -> CrushResult<T> {
    data_error(format!(
        "Received an unexpected record. Wanted an {} record, got a {}",
        wanted,
        r.record_type()
    ))
}

fn ttl(answer: &Record) -> Value {
    Value::Duration(Duration::seconds(answer.ttl() as i64))
}

fn query_internal(
    cfg: Query,
    client: SyncClient<impl ClientConnection>,
    depth: u32,
) -> CrushResult<Answer> {
    match cfg.record_type.as_ref() {
        "A" => perform_query(
            cfg,
            client,
            RecordType::A,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::A(ip)) => Ok(Row::new(vec![Value::from(ip.to_string()), ttl(answer)])),
                Some(r) => unexpected("A", r),
                None => data_error("No A record found"),
            },
            depth,
        ),
        "AAAA" => perform_query(
            cfg,
            client,
            RecordType::AAAA,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::AAAA(ip)) => Ok(Row::new(vec![Value::from(ip.to_string()), ttl(answer)])),
                Some(r) => unexpected("AAAA", r),
                None => data_error("No AAAA record found"),
            },
            depth,
        ),
        "CNAME" => perform_query(
            cfg,
            client,
            RecordType::CNAME,
            &A_STREAM_OUTPUT_TYPE,
            |_| data_error("Received an unexpected record."),
            depth,
        ),
        "NS" => perform_query(
            cfg,
            client,
            RecordType::NS,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::NS(ns)) => Ok(Row::new(vec![Value::from(ns.to_string()), ttl(answer)])),
                Some(r) => unexpected("NS", r),
                None => data_error("No NS record found"),
            },
            depth,
        ),
        "MX" => perform_query(
            cfg,
            client,
            RecordType::MX,
            &MX_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::MX(mx)) => Ok(Row::new(vec![
                    Value::from(mx.exchange().to_string()),
                    Value::Integer(mx.preference() as i128),
                    ttl(answer),
                ])),
                Some(r) => unexpected("MX", r),
                None => data_error("No MX record found"),
            },
            depth,
        ),
        "PTR" => perform_query(
            cfg,
            client,
            RecordType::PTR,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::PTR(ptr)) => Ok(Row::new(vec![Value::from(ptr.to_string()), ttl(answer)])),
                Some(r) => unexpected("PTR", r),
                None => data_error("No PTR record found"),
            },
            depth,
        ),
        "SOA" => perform_query(
            cfg,
            client,
            RecordType::SOA,
            &SOA_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::SOA(soa)) => Ok(Row::new(vec![
                    Value::from(soa.mname().to_string()),
                    Value::from(soa.rname().to_string()),
                    Value::from(soa.serial()),
                    Value::from(Duration::seconds(soa.refresh() as i64)),
                    Value::from(Duration::seconds(soa.retry() as i64)),
                    Value::from(Duration::seconds(soa.expire() as i64)),
                    ttl(answer),
                ])),
                Some(r) => unexpected("SOA", r),
                None => data_error("No SOA record found"),
            },
            depth,
        ),
        "SRV" => perform_query(
            cfg,
            client,
            RecordType::SRV,
            &SRV_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::SRV(srv)) => Ok(Row::new(vec![
                    Value::from(srv.target().to_string()),
                    Value::Integer(srv.priority() as i128),
                    Value::Integer(srv.weight() as i128),
                    Value::Integer(srv.port() as i128),
                    ttl(answer),
                ])),
                Some(r) => unexpected("SRV", r),
                None => data_error("No SRV record found"),
            },
            depth,
        ),
        "TXT" => perform_query(
            cfg,
            client,
            RecordType::TXT,
            &TXT_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::TXT(txt)) => Ok(Row::new(vec![Value::from(txt.txt_data()), ttl(answer)])),
                Some(r) => unexpected("TXT", r),
                None => data_error("No TXT record found"),
            },
            depth,
        ),
        _ => command_error(format!("Unknown DNS record type {}", &cfg.record_type)),
    }
}

/// Runs `$dns.query` to completion.
pub fn query(cfg: Query) -> CrushResult<Answer> {
    let address = create_address(&cfg.nameserver, cfg.port)?;
    let t = std_timeout(cfg.timeout)?;
    if cfg.tcp {
        let conn = TcpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?;
        query_internal(cfg, SyncClient::new(conn), 0)
    } else {
        let conn = UdpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?;
        query_internal(cfg, SyncClient::new(conn), 0)
    }
}

/// Runs `$dns.query_reverse`: the hostname as a string, or `$empty` if there is no
/// `PTR` record.
pub fn query_reverse(cfg: QueryReverse) -> CrushResult<Value> {
    let address = create_address(&cfg.nameserver, cfg.port)?;
    let t = std_timeout(cfg.timeout)?;
    if cfg.tcp {
        let conn = TcpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?;
        query_reverse_internal(cfg, SyncClient::new(conn))
    } else {
        let conn = UdpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?;
        query_reverse_internal(cfg, SyncClient::new(conn))
    }
}

fn query_reverse_internal(
    cfg: QueryReverse,
    client: SyncClient<impl ClientConnection>,
) -> CrushResult<Value> {
    let name = if cfg.address.contains(".") {
        Name::from(Ipv4Addr::from_str(&cfg.address)?)
    } else {
        Name::from(Ipv6Addr::from_str(&cfg.address)?)
    };

    let response = client
        .query(&name, DNSClass::IN, RecordType::PTR)
        .to_crush("DnsClientError")?;

    match response.answers().first() {
        None => Ok(Value::Empty),
        Some(answer) => match answer.data() {
            Some(RData::PTR(ptr)) => Ok(Value::from(ptr.to_string())),
            _ => data_error("Missing PTR record"),
        },
    }
}

/// Turns an `Answer` into the table stream value a native command responds with. The
/// rows are sent from their own thread, since the stream is bounded and is only read
/// once the response is being written.
pub fn answer_stream(answer: Answer) -> CrushResult<Value> {
    let (output, input) = streams(answer.columns.to_vec())?;
    std::thread::spawn(move || {
        for row in answer.rows {
            if output.send(row).is_err() {
                break;
            }
        }
    });
    Ok(Value::TableInputStream(Arc::new(input)))
}

/// The whole life of a native-dns command: negotiate, read the bound arguments, run
/// `command` on them, and write its result (or its error) back to crush. Exits the
/// process nonzero after an error.
pub fn run_native_command(name: &str, command: impl FnOnce(Value) -> CrushResult<Value>) {
    let result = (|| -> CrushResult<bool> {
        let mut stdout = std::io::stdout();
        negotiate_as_responder(&mut std::io::stdin(), &mut stdout, PUP_SUPPORTED_LIVE_VERSIONS)?;
        let env = Scope::create_root();
        match read_native_request(std::io::stdin(), &env).and_then(|(arguments, _input)| command(arguments)) {
            Ok(value) => {
                write_native_response(Ok(value.clone()), &mut stdout)?;
                stdout.flush()?;
                drop(stdout);
                match serialize_native_response_value(value, std::io::stdout())?.join() {
                    // The reader stopping early (`| head 1`) is a normal end.
                    Err(e) if !e.is_broken_pipe() && !e.is_send_disconnected() => Err(e),
                    _ => Ok(true),
                }
            }
            Err(e) => {
                write_native_response(Err(e), &mut stdout)?;
                stdout.flush()?;
                Ok(false)
            }
        }
    })();
    let _ = std::io::stdout().flush();
    match result {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("{}: {}", name, e.message());
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crush_lang::command::{OutputType, parse_signature};

    fn named(name: &str, knowledge: Knowledge) -> HelperArgument {
        HelperArgument { name: Some(name.to_string()), knowledge }
    }

    fn unnamed(knowledge: Knowledge) -> HelperArgument {
        HelperArgument { name: None, knowledge }
    }

    fn string(s: &str) -> Knowledge {
        Knowledge::Value(Value::from(s))
    }

    fn column_names(args: &[HelperArgument]) -> Vec<String> {
        match query_output_type(args).unwrap() {
            Value::Type(t) => match &*t {
                ValueType::TableInputStream(columns) => {
                    columns.iter().map(|c| c.name().to_string()).collect()
                }
                other => panic!("expected a table_input_stream type, got {}", other),
            },
            other => panic!("expected a type, got {}", other.value_type()),
        }
    }

    #[test]
    fn no_record_type_defaults_to_a() {
        assert_eq!(column_names(&[unnamed(string("example.com"))]), vec!["target", "ttl"]);
    }

    #[test]
    fn positional_record_type_is_respected() {
        let args = [unnamed(string("example.com")), unnamed(string("MX"))];
        assert_eq!(column_names(&args), vec!["target", "preference", "ttl"]);
    }

    /// Unnamed arguments fill the parameters not given by name, in order, so with
    /// `name` given by name the first unnamed argument is `record_type`.
    #[test]
    fn positional_record_type_after_a_named_name_is_respected() {
        let args = [named("name", string("example.com")), unnamed(string("MX"))];
        assert_eq!(column_names(&args), vec!["target", "preference", "ttl"]);
        let args = [unnamed(string("MX")), named("name", string("example.com"))];
        assert_eq!(column_names(&args), vec!["target", "preference", "ttl"]);
    }

    #[test]
    fn named_record_type_is_respected() {
        let args = [unnamed(string("example.com")), named("record_type", string("SOA"))];
        assert_eq!(
            column_names(&args),
            vec!["mname", "rname", "serial", "refresh", "retry", "expire", "ttl"]
        );
    }

    #[test]
    fn srv_and_txt_have_their_own_columns() {
        assert_eq!(
            column_names(&[named("record_type", string("SRV"))]),
            vec!["target", "priority", "weight", "port", "ttl"]
        );
        assert_eq!(column_names(&[named("record_type", string("TXT"))]), vec!["text", "ttl"]);
    }

    #[test]
    fn unresolved_record_type_falls_back() {
        for knowledge in [Knowledge::Type(ValueType::String), Knowledge::Unknown] {
            let args = [named("record_type", knowledge)];
            assert!(matches!(query_output_type(&args), Ok(Value::Empty)));
        }
    }

    /// Absent means the default, `A`: answered explicitly. Present but not known yet
    /// (named or positional) means `$empty`, i.e. the unknown static output.
    #[test]
    fn absent_record_type_is_a_but_unknown_record_type_falls_back() {
        assert_eq!(column_names(&[]), vec!["target", "ttl"]);
        assert_eq!(
            column_names(&[unnamed(string("a.test")), named("tcp", Knowledge::Value(Value::Bool(true)))]),
            vec!["target", "ttl"]
        );
        for args in [
            vec![unnamed(string("a.test")), unnamed(Knowledge::Unknown)],
            vec![unnamed(string("a.test")), unnamed(Knowledge::Type(ValueType::String))],
            vec![unnamed(string("a.test")), named("record_type", Knowledge::Unknown)],
        ] {
            assert!(matches!(query_output_type(&args), Ok(Value::Empty)));
        }
    }

    #[test]
    fn non_string_record_type_is_an_error() {
        let args = [named("record_type", Knowledge::Value(Value::Integer(1)))];
        assert!(query_output_type(&args).is_err());
    }

    #[test]
    fn invalid_record_type_literal_is_an_error_naming_the_valid_ones() {
        let args = [named("record_type", string("NOT_A_REAL_TYPE"))];
        let err = query_output_type(&args).err().unwrap();
        assert_eq!(
            err.message(),
            "Unknown DNS record type NOT_A_REAL_TYPE. Expected one of A, AAAA, CNAME, MX, NS, PTR, SOA, SRV, TXT."
        );
    }

    #[test]
    fn unrelated_named_arguments_are_ignored() {
        let args = [unnamed(string("example.com")), named("tcp", Knowledge::Value(Value::Bool(true)))];
        assert_eq!(column_names(&args), vec!["target", "ttl"]);
    }

    /// The static output in `query.signature` must be unknown: it's what crush uses
    /// whenever the helper can't answer, and `record_type` may then be anything.
    #[test]
    fn query_signature_output_is_unknown() {
        let sig = parse_signature(include_str!("../query.signature")).unwrap();
        assert!(matches!(&sig.output, OutputType::Unknown));
        assert_eq!(sig.helper.as_deref(), Some("dns.helper"));
        assert!(sig.dynamic_output);
    }

    #[test]
    fn query_reverse_signature_parses_without_a_helper() {
        let sig = parse_signature(include_str!("../query_reverse.signature")).unwrap();
        assert_eq!(sig.helper, None);
        assert!(matches!(&sig.output, OutputType::Known(ValueType::String)));
    }

    #[test]
    fn query_arguments_are_read() {
        let args = Value::Struct(crush_lang::data::r#struct::Struct::new(
            vec![
                ("name", Value::from("a.test")),
                ("record_type", Value::from("MX")),
                ("tcp", Value::Bool(true)),
                ("nameserver", Value::Empty),
                ("port", Value::Integer(5353)),
                ("no_follow_cname", Value::Bool(false)),
                ("timeout", Value::Duration(Duration::seconds(5))),
            ],
            None,
        ));
        let q = Query::from_arguments(args).unwrap();
        assert_eq!(q.name, "a.test");
        assert_eq!(q.record_type, "MX");
        assert!(q.tcp && !q.no_follow_cname);
        assert_eq!(q.nameserver, None);
        assert_eq!(q.port, 5353);
        assert_eq!(q.timeout, Duration::seconds(5));
    }
}
