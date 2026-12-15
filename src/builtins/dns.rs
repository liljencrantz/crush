//! The `$dns` namespace's builtins: `nameserver`, `search_paths` and `domain`, which only
//! read `/etc/resolv.conf`. `$dns.query` and `$dns.query_reverse` are native commands
//! (see `native-dns/`) that crush's module system merges into this namespace.

use crate::CrushResult;
use crate::builtins::external_error::ToCrushError;
use crate::data::list::List;
use crate::lang::command::OutputType::Known;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use signature::signature;
use std::fs::File;
use std::io::Read;

fn parse_resolv_conf() -> CrushResult<resolv_conf::Config> {
    let mut buf = Vec::with_capacity(8192);
    let mut f = File::open("/etc/resolv.conf")?;
    f.read_to_end(&mut buf)?;
    Ok(resolv_conf::Config::parse(&buf).to_crush("ResolveConfParseError")?)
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
