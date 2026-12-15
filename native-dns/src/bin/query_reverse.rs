//! `$dns.query_reverse`, as a native command. See the `native_dns` library for the
//! shared code.

fn main() {
    native_dns::run_native_command("query_reverse", |arguments| {
        native_dns::query_reverse(native_dns::QueryReverse::from_arguments(arguments)?)
    });
}
