//! `dns.helper`, the helper of the `native-dns` commands: computes `$dns.query`'s
//! output type from its record type (see `native_dns::query_output_type`). Every other
//! request gets `$empty`, meaning "use the static signature".

use crush_lang::helper::protocol::{HelperRequest, HelperRequestKind};
use crush_lang::helper::serve::serve;
use crush_lang::value::Value;

fn main() {
    let result = serve(|request: HelperRequest| match (&request.kind, request.command.as_str()) {
        (HelperRequestKind::Output { .. }, "query") => {
            native_dns::query_output_type(&request.arguments)
        }
        _ => Ok(Value::Empty),
    });
    if let Err(e) = result {
        eprintln!("dns.helper: {}", e.message());
        std::process::exit(1);
    }
}
