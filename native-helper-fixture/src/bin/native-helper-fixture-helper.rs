//! The helper of `$test.shape`: answers output-type and completion requests according
//! to the known value of `mode`, including the misbehaving ways (crash, hang, garbage).

use crush_lang::data::list::List;
use crush_lang::data::r#struct::Struct;
use crush_lang::errors::{CrushResult, command_error};
use crush_lang::helper::protocol::{HelperRequest, HelperRequestKind, Knowledge};
use crush_lang::helper::serve::{Responder, serve_on};
use crush_lang::value::{Value, ValueType};
use std::io::Write;
use std::sync::Arc;

const MODES: [&str; 7] = ["integer", "reject", "empty", "crash", "hang", "garbage", "other"];

fn mode(request: &HelperRequest) -> Option<String> {
    request.arguments.iter().find_map(|a| match (&a.name, &a.knowledge) {
        (Some(n), Knowledge::Value(Value::String(s))) if n == "mode" => Some(s.to_string()),
        _ => None,
    })
}

fn output(request: &HelperRequest) -> CrushResult<Value> {
    match mode(request).as_deref() {
        Some("integer") => Ok(Value::Type(Arc::new(ValueType::Integer))),
        Some("reject") => command_error("mode reject was rejected"),
        _ => Ok(Value::Empty),
    }
}

fn candidates() -> Value {
    Value::List(Arc::new(List::new_without_type(
        MODES
            .iter()
            .map(|m| {
                Value::Struct(Struct::new(
                    vec![("value", Value::from(*m)), ("description", Value::from(format!("the {} mode", m)))],
                    None,
                ))
            })
            .collect::<Vec<_>>(),
    )))
}

fn handle(request: HelperRequest, responder: Responder) {
    match &request.kind {
        HelperRequestKind::Output { .. } => match mode(&request).as_deref() {
            Some("crash") => std::process::exit(1),
            Some("hang") => drop(responder),
            Some("garbage") => {
                let mut out = std::io::stdout();
                let _ = out.write_all(b"garbage");
                let _ = out.flush();
            }
            _ => responder.reply(output(&request)),
        },
        HelperRequestKind::Complete { parameter, .. } => {
            if parameter.as_deref() == Some("mode") {
                responder.reply(Ok(candidates()));
            } else {
                responder.reply(Ok(Value::Empty));
            }
        }
    }
}

fn main() {
    if let Err(e) = serve_on(std::io::stdin(), std::io::stdout(), handle) {
        eprintln!("shape helper: {}", e.message());
        std::process::exit(1);
    }
}
