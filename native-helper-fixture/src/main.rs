//! `$test.shape`: a test-only native command that emits one row, `value` = "ok". Its
//! interesting half is the helper, `native-helper-fixture-helper`.

use crush_lang::data::table::{ColumnType, Row};
use crush_lang::errors::CrushResult;
use crush_lang::pipe::streams;
use crush_lang::serialization::{
    PUP_SUPPORTED_LIVE_VERSIONS, negotiate_as_responder, read_native_request,
    serialize_native_response_value, write_native_response,
};
use crush_lang::state::scope::Scope;
use crush_lang::value::{Value, ValueType};
use std::io::Write;
use std::sync::Arc;

fn run() -> CrushResult<()> {
    let mut stdout = std::io::stdout();
    negotiate_as_responder(&mut std::io::stdin(), &mut stdout, PUP_SUPPORTED_LIVE_VERSIONS)?;
    let env = Scope::create_root();
    read_native_request(std::io::stdin(), &env)?;
    let (output, input) = streams(vec![ColumnType::new("value", ValueType::String, "always \"ok\".")])?;
    output.send(Row::new(vec![Value::from("ok")]))?;
    drop(output);
    let value = Value::TableInputStream(Arc::new(input));
    write_native_response(Ok(value.clone()), &mut stdout)?;
    drop(stdout);
    serialize_native_response_value(value, std::io::stdout())?.join()?;
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        let _ = std::io::stdout().flush();
        eprintln!("shape: {}", e.message());
        std::process::exit(1);
    }
}
