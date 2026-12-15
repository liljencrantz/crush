//! `$dns.query`, as a native command. See the `native_dns` library for the shared code.

fn main() {
    native_dns::run_native_command("query", |arguments| {
        native_dns::answer_stream(native_dns::query(native_dns::Query::from_arguments(arguments)?)?)
    });
}
