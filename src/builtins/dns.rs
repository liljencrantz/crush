use crate::CrushResult;
use crate::data::list::List;
use crate::data::table::{ColumnType, Row};
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::{OutputType, PipeInputType};
use crate::builtins::external_error::ToCrushError;
use crate::lang::errors::{command_error, data_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use chrono::Duration;
use signature::signature;
use std::fs::File;
use std::io::Read;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use trust_dns_client::client::{Client, ClientConnection, SyncClient};
use trust_dns_client::rr::{DNSClass, Name, RData, Record, RecordType};
use trust_dns_client::tcp::TcpClientConnection;
use trust_dns_client::udp::UdpClientConnection;

static A_STREAM_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("target", ValueType::String, "the IP address the record resolves to."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

static MX_STREAM_OUTPUT_TYPE: [ColumnType; 3] = [
    ColumnType::new("target", ValueType::String, "the hostname of the mail server."),
    ColumnType::new("preference", ValueType::Integer, "the mail server's preference; lower values are tried first."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

static SOA_STREAM_OUTPUT_TYPE: [ColumnType; 7] = [
    ColumnType::new("mname", ValueType::String, "the hostname of the zone's primary name server."),
    ColumnType::new("rname", ValueType::String, "the email address of the zone's administrator, with the first `.` in place of `@`."),
    ColumnType::new("serial", ValueType::Integer, "the zone file's serial number, incremented on every change."),
    ColumnType::new("refresh", ValueType::Duration, "how often secondary name servers should check for zone updates."),
    ColumnType::new("retry", ValueType::Duration, "how long a secondary name server should wait before retrying a failed zone transfer."),
    ColumnType::new("expire", ValueType::Duration, "how long a secondary name server may keep serving stale data before it must stop."),
    ColumnType::new("ttl", ValueType::Duration, "the minimum time other name servers may cache a negative (non-existence) answer for this zone."),
];

static SRV_STREAM_OUTPUT_TYPE: [ColumnType; 5] = [
    ColumnType::new("target", ValueType::String, "the hostname providing the service."),
    ColumnType::new("priority", ValueType::Integer, "the target's priority; lower values are tried first."),
    ColumnType::new("weight", ValueType::Integer, "the relative weight for targets sharing the same priority."),
    ColumnType::new("port", ValueType::Integer, "the port the service is available on."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

static TXT_STREAM_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("text", ValueType::Binary, "the record's raw text data."),
    ColumnType::new("ttl", ValueType::Duration, "how long this record may be cached."),
];

/// How many CNAME hops `query_internal` will follow before giving up. A nameserver
/// (malicious, compromised, or spoofed -- plain UDP DNS has no cryptographic
/// integrity) could otherwise return a CNAME chain that cycles back on itself,
/// causing unbounded recursion with a fresh network round trip at every hop.
const MAX_CNAME_DEPTH: u32 = 8;

/// Computes `$dns.query`'s real output type: it depends entirely on `record_type`,
/// mirroring `query_internal`'s own match on it exactly (see that function's doc for
/// each type's columns). `record_type` can be given either by name or positionally (the
/// `example`s show `$dns.query NAME RECORD_TYPE`), so both are checked here -- the
/// second unnamed argument is `record_type` the same way the real parser would bind it,
/// since `name` is the first positional field.
///
/// One thing this can never predict: if the response's first answer is itself a `CNAME`
/// and `no_follow_cname` is set (or `record_type` is already `CNAME`), `perform_query`
/// emits `A_STREAM_OUTPUT_TYPE` regardless of `record_type` -- that depends on the
/// actual DNS response, which doesn't exist yet at this point. This reports the type
/// `$dns.query` produces in the ordinary case.
fn query_dynamic_output(
    _receiver: Option<crate::lang::argument::ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut record_type: Option<String> = None;
    let mut unresolved = false;
    let mut positional_index = 0usize;

    let mut classify = |arg: &ValidationArgument| -> CrushResult<()> {
        match &arg.value {
            ArgumentValue::Value(Value::String(s)) => {
                record_type = Some(s.to_string());
                Ok(())
            }
            ArgumentValue::Unknown | ArgumentValue::Type(_) => {
                unresolved = true;
                Ok(())
            }
            ArgumentValue::Value(_) => arg.error("`record_type` must be given a string value"),
        }
    };

    for arg in arguments {
        match &arg.argument_type {
            Some(name) if name == "record_type" => classify(arg)?,
            Some(_) => {}
            None => {
                if positional_index == 1 {
                    classify(arg)?;
                }
                positional_index += 1;
            }
        }
    }

    let record_type = match record_type {
        Some(s) => s,
        None if unresolved => return Ok(OutputType::Unknown),
        None => "A".to_string(),
    };

    let columns: &[ColumnType] = match record_type.as_str() {
        "A" | "AAAA" | "NS" | "PTR" | "CNAME" => &A_STREAM_OUTPUT_TYPE,
        "MX" => &MX_STREAM_OUTPUT_TYPE,
        "SOA" => &SOA_STREAM_OUTPUT_TYPE,
        "SRV" => &SRV_STREAM_OUTPUT_TYPE,
        "TXT" => &TXT_STREAM_OUTPUT_TYPE,
        _ => {
            return command_error(format!(
                "Unknown DNS record type {}. Expected one of A, AAAA, CNAME, MX, NS, PTR, SOA, SRV, TXT.",
                record_type
            ));
        }
    };

    Ok(OutputType::Known(ValueType::table_input_stream(columns)))
}

#[signature(
    dns.query,
    can_block = true,
    needs_scope = false,
    short = "Look up a DNS record.",
    long = "The columns of the returned table depend on `record_type`:",
    long = "",
    long = " * `A`, `AAAA`, `NS`, `PTR`, and `CNAME`: `target` (string) and `ttl` (duration).",
    long = " * `MX`: `target`, `preference` (integer), and `ttl`.",
    long = " * `SRV`: `target`, `priority`, `weight`, `port` (all integer), and `ttl`.",
    long = " * `TXT`: `text` (binary) and `ttl`.",
    long = " * `SOA`: `mname`, `rname` (strings), `serial` (integer), and `refresh`,",
    long = "   `retry`, `expire`, and `ttl` (all durations).",
    long = "",
    long = "If a response's first answer is a `CNAME` record, it's followed",
    long = "transparently and the query is retried against the alias's target -- up to 8",
    long = "hops, after which a chain that still hasn't resolved is a hard error rather",
    long = "than being followed forever (a spoofed or compromised nameserver could",
    long = "otherwise cause unbounded recursion, since plain UDP DNS has no cryptographic",
    long = "integrity). Set `no_follow_cname=$true`, or query for the `CNAME` record type",
    long = "directly, to see the alias itself instead of following it.",
    long = "",
    long = "If `nameserver` isn't given, the first nameserver listed in",
    long = "`/etc/resolv.conf` is used (see `$dns.nameserver`). `name` is always looked up",
    long = "exactly as given -- unlike most system resolvers, this does not consult",
    long = "`/etc/resolv.conf`'s search domains (see `$dns.search_paths`) to expand an",
    long = "unqualified name.",
    example = "$dns.query \"www.google.com\" AAAA",
    example = "$dns.query \"example.com\" MX",
    example = "# See the alias itself instead of transparently following it",
    example = "$dns.query \"www.example.com\" CNAME",
    dynamic_output = query_dynamic_output,
)]
struct Query {
    #[description("DNS record to look up.")]
    name: String,

    #[description("DNS record type.")]
    #[values("A", "AAAA", "CNAME", "MX", "NS", "PTR", "SOA", "SRV", "TXT")]
    #[default("A")]
    record_type: String,

    #[description("use TCP as the transport instead of UDP.")]
    #[default(false)]
    tcp: bool,

    #[description(
        "the nameserver to talk to. If none is given, use the nameservers configured in `/etc/resolv.conf`."
    )]
    nameserver: Option<String>,

    #[description("port to talk to the nameserver on.")]
    #[default(53)]
    port: i128,

    #[description(
        "if a CNAME record is encountered, do not follow it. Show the actual CNAME record instead."
    )]
    #[default(false)]
    no_follow_cname: bool,

    #[description("connection timeout.")]
    #[default(Duration::seconds(5))]
    timeout: Duration,
}

impl Query {
    fn with_name(self, name: String) -> Self {
        Self { name, ..self }
    }
}

fn parse_resolv_conf() -> CrushResult<resolv_conf::Config> {
    let mut buf = Vec::with_capacity(8192);
    let mut f = File::open("/etc/resolv.conf")?;
    f.read_to_end(&mut buf)?;
    Ok(resolv_conf::Config::parse(&buf).to_crush("ResolveConfParseError")?)
}

fn perform_query(
    cfg: Query,
    context: CommandContext,
    client: SyncClient<impl ClientConnection>,
    query_record_type: RecordType,
    output_signature: &[ColumnType],
    process_record_callback: fn(&Record) -> CrushResult<Row>,
    depth: u32,
) -> CrushResult<()> {
    let response = client.query(
        &Name::from_str(&cfg.name).to_crush("DnsProtoError")?,
        DNSClass::IN,
        query_record_type,
    ).to_crush("DnsClientError")?;

    if let Some(answer) = response.answers().first() {
        if let Some(RData::CNAME(cname)) = answer.data() {
            if cfg.no_follow_cname || query_record_type == RecordType::CNAME {
                let output = context.initialize_output(&A_STREAM_OUTPUT_TYPE)?;
                return output.send(Row::new(vec![
                    Value::from(cname.to_string()),
                    Value::from(Duration::seconds(answer.ttl() as i64)),
                ]));
            }
            if depth >= MAX_CNAME_DEPTH {
                return data_error(format!(
                    "CNAME chain for `{}` is too long (more than {} hops)",
                    cfg.name, MAX_CNAME_DEPTH,
                ));
            }
            return query_internal(cfg.with_name(cname.to_string()), context, client, depth + 1);
        }
    }

    let output = context.initialize_output(output_signature)?;

    for answer in response.answers() {
        output.send(process_record_callback(answer)?)?;
    }
    Ok(())
}

fn query_internal(
    cfg: Query,
    context: CommandContext,
    client: SyncClient<impl ClientConnection>,
    depth: u32,
) -> CrushResult<()> {
    match cfg.record_type.as_ref() {
        "A" => perform_query(
            cfg,
            context,
            client,
            RecordType::A,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::A(ip)) => Ok(Row::new(vec![
                    Value::from(ip.to_string()),
                    Value::from(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an A record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No A record found"),
            },
            depth,
        ),
        "AAAA" => perform_query(
            cfg,
            context,
            client,
            RecordType::AAAA,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::AAAA(ip)) => Ok(Row::new(vec![
                    Value::from(ip.to_string()),
                    Value::from(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an AAAA record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No AAAA record found"),
            },
            depth,
        ),
        "CNAME" => perform_query(
            cfg,
            context,
            client,
            RecordType::CNAME,
            &A_STREAM_OUTPUT_TYPE,
            |_| data_error("Received an unexpected record."),
            depth,
        ),
        "NS" => perform_query(
            cfg,
            context,
            client,
            RecordType::NS,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::NS(ip)) => Ok(Row::new(vec![
                    Value::from(ip.to_string()),
                    Value::from(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an NS record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No NS record found"),
            },
            depth,
        ),
        "MX" => perform_query(
            cfg,
            context,
            client,
            RecordType::MX,
            &MX_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::MX(mx)) => Ok(Row::new(vec![
                    Value::from(mx.exchange().to_string()),
                    Value::Integer(mx.preference() as i128),
                    Value::Duration(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an MX record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No MX record found"),
            },
            depth,
        ),
        "PTR" => perform_query(
            cfg,
            context,
            client,
            RecordType::PTR,
            &A_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::PTR(ip)) => Ok(Row::new(vec![
                    Value::from(ip.to_string()),
                    Value::from(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an PTR record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No PTR record found"),
            },
            depth,
        ),
        "SOA" => perform_query(
            cfg,
            context,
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
                    Value::from(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an SOA record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No SOA record found"),
            },
            depth,
        ),
        "SRV" => perform_query(
            cfg,
            context,
            client,
            RecordType::SRV,
            &SRV_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::SRV(srv)) => Ok(Row::new(vec![
                    Value::from(srv.target().to_string()),
                    Value::Integer(srv.priority() as i128),
                    Value::Integer(srv.weight() as i128),
                    Value::Integer(srv.port() as i128),
                    Value::Duration(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an SRV record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No SRV record found"),
            },
            depth,
        ),
        "TXT" => perform_query(
            cfg,
            context,
            client,
            RecordType::TXT,
            &TXT_STREAM_OUTPUT_TYPE,
            |answer| match answer.data() {
                Some(RData::TXT(txt)) => Ok(Row::new(vec![
                    Value::from(txt.txt_data()),
                    Value::Duration(Duration::seconds(answer.ttl() as i64)),
                ])),
                Some(r) => data_error(format!(
                    "Received an unexpected record. Wanted an TXT record, got a {}",
                    r.record_type().to_string()
                )),
                None => data_error("No TXT record found"),
            },
            depth,
        ),
        _ => command_error(format!("Unknown DNS record type {}", &cfg.record_type)),
    }
}

fn create_address(nameserver: &Option<String>, port: i128) -> CrushResult<SocketAddr> {
    let srv = match nameserver {
        None => parse_resolv_conf()?
            .nameservers
            .get(0)
            .ok_or("No nameservers configured")?
            .to_string(),

        Some(server) => server.to_string(),
    };

    Ok(format!("{}:{}", srv, port).parse()?)
}

fn query(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Query::parse(context.remove_arguments(), &context.global_state.printer())?;
    let address = create_address(&cfg.nameserver, cfg.port)?;
    let t = cfg
        .timeout
        .num_nanoseconds()
        .map(|us| core::time::Duration::from_nanos(us as u64))
        .ok_or("Out of bounds timeout")?;
    if cfg.tcp {
        let conn = TcpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?;
        query_internal(cfg, context, SyncClient::new(conn), 0)
    } else {
        let conn = UdpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?;
        query_internal(cfg, context, SyncClient::new(conn), 0)
    }
}

#[signature(
    dns.query_reverse,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::String),
    short = "Perform a reverse DNS lookup on a given IP address.",
    long = "Looks up the hostname associated with `address` via a `PTR` record,",
    long = "automatically building the reverse-lookup name DNS uses for this (e.g. under",
    long = "`in-addr.arpa` for IPv4, `ip6.arpa` for IPv6) -- `address` should be given as",
    long = "a plain, forward IP address, not already reversed. Returns the hostname as a",
    long = "plain string, or nothing if no `PTR` record exists for that address. Unlike",
    long = "`$dns.query`, this never follows a `CNAME`; a reverse zone is not expected to",
    long = "contain one.",
    example = "$dns.query_reverse \"127.0.0.1\"",
)]
struct QueryReverse {
    #[description("IP address to look up. Can be either IPv4 or IPv6.")]
    address: String,

    #[description("use TCP connection instead of UDP.")]
    #[default(false)]
    tcp: bool,

    #[description("override the nameserver to talk to.")]
    nameserver: Option<String>,

    #[description("DNS port.")]
    #[default(53)]
    port: i128,

    #[description("connection timeout.")]
    #[default(Duration::seconds(5))]
    timeout: Duration,
}

fn query_reverse(mut context: CommandContext) -> CrushResult<()> {
    let cfg = QueryReverse::parse(context.remove_arguments(), &context.global_state.printer())?;
    let address = create_address(&cfg.nameserver, cfg.port)?;

    let t = cfg
        .timeout
        .num_nanoseconds()
        .map(|us| core::time::Duration::from_nanos(us as u64))
        .ok_or("Out of bounds timeout")?;

    if cfg.tcp {
        query_reverse_internal(
            cfg,
            context,
            SyncClient::new(TcpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?),
        )
    } else {
        query_reverse_internal(
            cfg,
            context,
            SyncClient::new(UdpClientConnection::with_timeout(address, t).to_crush("DnsClientError")?),
        )
    }
}

fn query_reverse_internal(
    cfg: QueryReverse,
    context: CommandContext,
    client: SyncClient<impl ClientConnection>,
) -> CrushResult<()> {
    let name = if cfg.address.contains(".") {
        Name::from(Ipv4Addr::from_str(&cfg.address)?)
    } else {
        Name::from(Ipv6Addr::from_str(&cfg.address)?)
    };

    let response = client.query(&name, DNSClass::IN, RecordType::PTR).to_crush("DnsClientError")?;

    match response.answers().first() {
        None => Ok(()),
        Some(answer) => match answer.data() {
            Some(RData::PTR(ip)) => context.output.send(Value::from(ip.to_string())),
            _ => data_error("Missing PTR record"),
        },
    }
}

#[signature(
    dns.nameserver,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::List(Box::new(ValueType::String))),
    short = "List of default nameservers.",
    long = "Reads the nameservers configured in `/etc/resolv.conf` -- no network query",
    long = "is made. This is exactly what `$dns.query`/`$dns.query_reverse` themselves fall",
    long = "back to when their own `nameserver` argument is left unset (specifically, the",
    long = "first one listed).",
)]
struct Nameserver {}

fn nameserver(context: CommandContext) -> CrushResult<()> {
    let rc = parse_resolv_conf()?;
    context.output.send(
        List::new(
            ValueType::String,
            rc.nameservers
                .iter()
                .map(|n| Value::from(n.to_string()))
                .collect::<Vec<_>>(),
        )
        .into(),
    )
}

#[signature(
    dns.search_paths,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::List(Box::new(ValueType::String))),
    short = "List of DNS search paths.",
    long = "Reads the DNS search domains configured in `/etc/resolv.conf` -- no network",
    long = "query is made. A system resolver normally appends these, in order, to an",
    long = "unqualified hostname before giving up (e.g. trying `host.example.com` when",
    long = "asked to resolve plain `host`); `$dns.query` does not apply this itself --",
    long = "`name` is always looked up exactly as given.",
)]
struct SearchPaths {}

fn search_paths(context: CommandContext) -> CrushResult<()> {
    let rc = parse_resolv_conf()?;
    context.output.send(
        List::new(
            ValueType::String,
            rc.get_search()
                .map(|s| s.iter().map(|n| Value::from(n.to_string())).collect())
                .unwrap_or(vec![]),
        )
        .into(),
    )
}

#[signature(
    dns.domain,
    can_block = true,
    needs_scope = false,
    short = "DNS domain, if any.",
    long = "Reads the local domain configured in `/etc/resolv.conf`'s `domain` line, if",
    long = "any -- no network query is made. Returns `$empty` if none is configured.",
    output = Known(ValueType::Any),
)]
struct Domain {}

fn domain(context: CommandContext) -> CrushResult<()> {
    let rc = parse_resolv_conf()?;
    context.output.send(
        rc.get_domain()
            .map(|d| Value::from(d))
            .unwrap_or(Value::Empty),
    )
}

static DNS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "query" => Entry::Value(|| Ok(Value::Command(Query::create_command()))),
    "query_reverse" => Entry::Value(|| Ok(Value::Command(QueryReverse::create_command()))),
    "nameserver" => Entry::Value(|| Ok(Value::Command(Nameserver::create_command()))),
    "search_paths" => Entry::Value(|| Ok(Value::Command(SearchPaths::create_command()))),
    "domain" => Entry::Value(|| Ok(Value::Command(Domain::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "dns",
        "DNS querying and metadata.",
        Some(
            "DNS, the Domain Name System (https://en.wikipedia.org/wiki/Domain_Name_System), \
             is the internet's distributed naming system -- it translates human-readable \
             domain names like `example.com` into the numeric IP addresses computers actually \
             use to connect to each other, along with a handful of other record types (mail \
             servers, text records, service discovery, ...).\n\n\
             It's hierarchical and distributed rather than a single lookup table: no one \
             server holds every record. A name is resolved by delegating from root servers \
             down through top-level-domain servers to the domain's own authoritative servers, \
             though in practice a query is usually answered by a caching resolver (see \
             `$dns.nameserver`) long before it needs to walk that whole chain."
                .into(),
        ),
        &DNS_COMMANDS,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn named_arg(name: &str, value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: Some(name.to_string()),
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn unnamed_arg(value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn column_names(args: &[ValidationArgument]) -> Vec<String> {
        match query_dynamic_output(None, PipeInputType::None, args).unwrap() {
            OutputType::Known(ValueType::TableInputStream(columns)) => {
                columns.iter().map(|c| c.name().to_string()).collect()
            }
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn no_record_type_defaults_to_a() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("example.com")))];
        assert_eq!(column_names(&args), vec!["target", "ttl"]);
    }

    #[test]
    fn positional_record_type_is_respected() {
        let args = vec![
            unnamed_arg(ArgumentValue::Value(crate::value_literal!("example.com"))),
            unnamed_arg(ArgumentValue::Value(crate::value_literal!("MX"))),
        ];
        assert_eq!(column_names(&args), vec!["target", "preference", "ttl"]);
    }

    #[test]
    fn named_record_type_is_respected() {
        let args = vec![
            unnamed_arg(ArgumentValue::Value(crate::value_literal!("example.com"))),
            named_arg("record_type", ArgumentValue::Value(crate::value_literal!("SOA"))),
        ];
        assert_eq!(
            column_names(&args),
            vec!["mname", "rname", "serial", "refresh", "retry", "expire", "ttl"]
        );
    }

    #[test]
    fn srv_and_txt_have_their_own_columns() {
        let srv_args = vec![named_arg("record_type", ArgumentValue::Value(crate::value_literal!("SRV")))];
        assert_eq!(
            column_names(&srv_args),
            vec!["target", "priority", "weight", "port", "ttl"]
        );

        let txt_args = vec![named_arg("record_type", ArgumentValue::Value(crate::value_literal!("TXT")))];
        assert_eq!(column_names(&txt_args), vec!["text", "ttl"]);
    }

    #[test]
    fn unresolved_record_type_falls_back_to_unknown() {
        let args = vec![named_arg("record_type", ArgumentValue::Type(ValueType::String))];
        match query_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn non_string_record_type_is_an_error() {
        let args = vec![named_arg("record_type", ArgumentValue::Value(Value::Integer(1)))];
        assert!(query_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn invalid_record_type_literal_is_an_error() {
        let args = vec![named_arg(
            "record_type",
            ArgumentValue::Value(crate::value_literal!("NOT_A_REAL_TYPE")),
        )];
        assert!(query_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn unrelated_named_arguments_are_ignored() {
        let args = vec![
            unnamed_arg(ArgumentValue::Value(crate::value_literal!("example.com"))),
            named_arg("tcp", ArgumentValue::Value(Value::Bool(true))),
        ];
        assert_eq!(column_names(&args), vec!["target", "ttl"]);
    }
}
