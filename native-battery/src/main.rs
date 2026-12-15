//! `$host.battery`: lists the host's batteries, as a native command.
//!
//! Formerly a builtin (in `src/builtins/host.rs`); moved out so crush itself no longer
//! depends on the `battery` crate. Every column is a scalar, so this uses
//! `crush-restricted-lang`, like `native-procs`/`native-threads`. It's never installed
//! setuid, so -- like `native-fault` -- it does no privilege hardening.
//!
//! A host has at most a handful of batteries, so every row is read before anything is
//! written: a failure from the `battery` crate is then always a structured error
//! response, labelled `BatteryError` exactly as the builtin's was.

use battery::units::Time;
use crush_restricted_lang::errors::{RestrictedResult, ToRestrictedError, error};
use crush_restricted_lang::value::{
    RestrictedColumnFormat, RestrictedColumnType, RestrictedRow, RestrictedTableInput, RestrictedValue,
    RestrictedValueType, restricted_table_stream,
};
use crush_restricted_lang::{
    RestrictedOutcome, negotiate_restricted_protocol_version, read_restricted_request_minimal,
    serialize_writer_minimal, write_restricted_response_minimal,
};
use std::io::Write;

fn maybe(t: RestrictedValueType) -> RestrictedValueType {
    RestrictedValueType::OneOf(vec![t, RestrictedValueType::Empty])
}

/// Mirrors `battery.signature`'s own `output` block (which can't express a column's
/// display format, so the formats live only here, on the wire).
fn column_types() -> Vec<RestrictedColumnType> {
    use RestrictedColumnFormat::{Percentage, Temperature};
    use RestrictedValueType::{Duration, Float, Integer, String};
    vec![
        RestrictedColumnType::new("vendor", maybe(String)),
        RestrictedColumnType::new("model", maybe(String)),
        RestrictedColumnType::new("technology", String),
        RestrictedColumnType::new("cycle_count", maybe(Integer)),
        RestrictedColumnType::new_with_format("temperature", Temperature, maybe(Float)),
        RestrictedColumnType::new("voltage", Float),
        RestrictedColumnType::new_with_format("health", Percentage, Float),
        RestrictedColumnType::new("state", String),
        RestrictedColumnType::new_with_format("charge", Percentage, Float),
        RestrictedColumnType::new("time_to_full", maybe(Duration)),
        RestrictedColumnType::new("time_to_empty", maybe(Duration)),
    ]
}

fn or_empty(v: Option<RestrictedValue>) -> RestrictedValue {
    v.unwrap_or(RestrictedValue::Empty)
}

fn duration(tm: Option<Time>) -> RestrictedValue {
    or_empty(tm.map(|t| RestrictedValue::from(chrono::Duration::seconds(t.value as i64))))
}

fn rows() -> RestrictedResult<Vec<RestrictedRow>> {
    let manager = battery::Manager::new().to_restricted("BatteryError")?;
    let mut rows = Vec::new();
    for battery in manager.batteries().to_restricted("BatteryError")? {
        let battery = battery.to_restricted("BatteryError")?;
        rows.push(vec![
            or_empty(battery.vendor().map(RestrictedValue::from)),
            or_empty(battery.model().map(RestrictedValue::from)),
            RestrictedValue::from(battery.technology().to_string()),
            or_empty(battery.cycle_count().map(RestrictedValue::from)),
            or_empty(battery.temperature().map(|t| RestrictedValue::from(t.value as f64))),
            RestrictedValue::from(battery.voltage().value as f64),
            RestrictedValue::from(battery.state_of_health().value as f64),
            RestrictedValue::from(battery.state().to_string()),
            RestrictedValue::from(battery.state_of_charge().value as f64),
            duration(battery.time_to_full()),
            duration(battery.time_to_empty()),
        ]);
    }
    Ok(rows)
}

/// A stream already holding every row: the sending half is dropped once they're all
/// queued, which ends the stream.
fn stream(rows: Vec<RestrictedRow>) -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
    let (output, input) = restricted_table_stream(column_types());
    let producer = std::thread::Builder::new()
        .name("native-battery-producer".to_string())
        .spawn(move || {
            for row in rows {
                if output.send(row).is_err() {
                    break;
                }
            }
        })?;
    Ok((input, producer))
}

fn run_with_request<R: std::io::Read>(mut reader: R, destination: &mut dyn Write) -> RestrictedResult<()> {
    negotiate_restricted_protocol_version(&mut reader, destination)?;
    // `$host.battery` takes no arguments and no input, but the request is still read,
    // so a malformed one is reported like any other failure.
    let result = read_restricted_request_minimal(reader).and_then(|_| rows()).and_then(stream);
    match result {
        Ok((input, producer)) => {
            write_restricted_response_minimal(&[], Ok(()), destination)?;
            let written = match serialize_writer_minimal(RestrictedOutcome::Table(input), std::io::stdout())?.join() {
                Err(err) if err.is_broken_pipe() => Ok(()),
                other => other,
            };
            match (producer.join(), written) {
                (Ok(()), written) => written,
                (Err(_), Err(e)) => Err(e),
                (Err(_), Ok(())) => error("native-battery's row-producing thread panicked"),
            }
        }
        Err(e) => {
            let message = e.message();
            write_restricted_response_minimal(&[], Err(e), destination)?;
            error(message)
        }
    }
}

fn main() {
    if let Err(e) = run_with_request(std::io::stdin(), &mut std::io::stdout()) {
        let _ = std::io::stdout().flush();
        eprintln!("battery: {}", e.message());
        std::process::exit(1);
    }
}
