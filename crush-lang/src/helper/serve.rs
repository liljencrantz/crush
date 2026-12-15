//! The helper side of the helper protocol: the loop a helper binary runs. It negotiates
//! the pup handshake, then reads requests until end of input, handing each to a handler
//! together with a `Responder` that may be answered later and from any thread, so
//! replies can go out in a different order than the requests came in.

use crate::lang::errors::{CrushResult, data_error};
use crate::lang::helper::protocol::{HelperRequest, write_reply};
use crate::lang::serialization::{
    PUP_SUPPORTED_LIVE_VERSIONS, deserialize_reader_sync, negotiate_as_responder,
};
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

/// The means of answering exactly one request. Dropping it without calling `reply`
/// sends nothing (crush will time the request out).
pub struct Responder {
    id: u64,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Responder {
    /// Sends the reply. The writer lock is held for the whole reply, and the writer is
    /// flushed, so frames of different replies are never interleaved. A write failure
    /// means crush has gone away; there is nobody left to tell, so it is ignored.
    pub fn reply(self, reply: CrushResult<Value>) {
        let mut w = match self.writer.lock() {
            Ok(w) => w,
            Err(p) => p.into_inner(),
        };
        if write_reply(&mut **w, self.id, reply).is_ok() {
            let _ = w.flush();
        }
    }
}

/// Best-effort extraction of the id of a request that failed to parse as a whole.
fn request_id(v: &Value) -> Option<u64> {
    match v {
        Value::Struct(s) => match s.get("id") {
            Some(Value::Integer(i)) => u64::try_from(i).ok(),
            _ => None,
        },
        _ => None,
    }
}

/// Runs the helper protocol over the given streams until end of input.
pub fn serve_on(
    read: impl Read + Send + 'static,
    write: impl Write + Send + 'static,
    handler: impl Fn(HelperRequest, Responder) + Send + Sync + 'static,
) -> CrushResult<()> {
    let mut read = BufReader::new(read);
    let mut raw_write: Box<dyn Write + Send> = Box::new(write);
    negotiate_as_responder(&mut read, &mut raw_write, PUP_SUPPORTED_LIVE_VERSIONS)?;
    let writer = Arc::new(Mutex::new(raw_write));
    let env = Scope::create_root();
    loop {
        if read.fill_buf()?.is_empty() {
            return Ok(());
        }
        let value = deserialize_reader_sync(&mut read, &env)?;
        let id = request_id(&value);
        match HelperRequest::from_value(value) {
            Ok(request) => {
                let responder = Responder { id: request.id, writer: writer.clone() };
                handler(request, responder);
            }
            // A request this helper can't parse, perhaps a shape from a newer crush,
            // gets `$empty` -- "no answer", so crush falls back -- rather than an
            // error, which crush would report as a validation error.
            Err(_) => match id {
                Some(id) => Responder { id, writer: writer.clone() }.reply(Ok(Value::Empty)),
                None => return data_error("Unreadable helper request: no usable id"),
            },
        }
    }
}

/// Runs the helper protocol on stdin/stdout, answering each request synchronously.
pub fn serve(
    handler: impl Fn(HelperRequest) -> CrushResult<Value> + Send + Sync + 'static,
) -> CrushResult<()> {
    serve_on(std::io::stdin(), std::io::stdout(), move |request, responder| {
        responder.reply(handler(request));
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::errors::command_error;
    use crate::lang::helper::protocol::{HelperRequestKind, PipeInput, read_reply};
    use crate::lang::serialization::{negotiate_as_initiator, serialize_writer_sync};
    use std::os::unix::net::UnixStream;

    fn request(id: u64) -> HelperRequest {
        HelperRequest {
            id,
            command: "c".to_string(),
            arguments: vec![],
            kind: HelperRequestKind::Output { input: PipeInput::None, receiver: None },
        }
    }

    fn connect(
        handler: impl Fn(HelperRequest, Responder) + Send + Sync + 'static,
    ) -> (UnixStream, std::thread::JoinHandle<CrushResult<()>>) {
        let (a, b) = UnixStream::pair().unwrap();
        let r = b.try_clone().unwrap();
        let t = std::thread::spawn(move || serve_on(r, b, handler));
        (a, t)
    }

    #[test]
    fn serve_answers_requests_out_of_order() {
        let held: Mutex<Option<Responder>> = Mutex::new(None);
        let (mut a, t) = connect(move |req, resp| {
            if req.id == 1 {
                *held.lock().unwrap() = Some(resp);
            } else {
                resp.reply(Ok(Value::from("two")));
                held.lock().unwrap().take().unwrap().reply(Ok(Value::from("one")));
            }
        });
        let mut r = a.try_clone().unwrap();
        negotiate_as_initiator(&mut a, &mut r, None).unwrap();
        serialize_writer_sync(request(1).to_value(), &mut a).unwrap();
        serialize_writer_sync(request(2).to_value(), &mut a).unwrap();
        a.flush().unwrap();
        let env = Scope::create_root();
        let (id, v) = read_reply(&mut r, &env).unwrap();
        assert_eq!(id, 2);
        assert_eq!(v.unwrap().to_string(), "two");
        let (id, v) = read_reply(&mut r, &env).unwrap();
        assert_eq!(id, 1);
        assert_eq!(v.unwrap().to_string(), "one");
        drop(a);
        drop(r);
        t.join().unwrap().unwrap();
    }

    #[test]
    fn serve_returns_at_end_of_input() {
        let (mut a, t) = connect(|_, _| {});
        let mut r = a.try_clone().unwrap();
        negotiate_as_initiator(&mut a, &mut r, None).unwrap();
        drop(a);
        drop(r);
        t.join().unwrap().unwrap();
    }

    /// A request this helper can't parse (e.g. a shape from a newer crush) must not
    /// fail anything: it gets `$empty`, which crush treats as "no answer" and falls
    /// back on. The handler never sees it.
    #[test]
    fn malformed_request_with_id_gets_empty_reply() {
        let (mut a, t) = connect(|_, resp| resp.reply(Ok(Value::from("handled"))));
        let mut r = a.try_clone().unwrap();
        negotiate_as_initiator(&mut a, &mut r, None).unwrap();
        let bad = Value::Struct(crate::lang::data::r#struct::Struct::new(
            vec![("id", Value::Integer(7))],
            None,
        ));
        serialize_writer_sync(bad, &mut a).unwrap();
        a.flush().unwrap();
        let env = Scope::create_root();
        let (id, v) = read_reply(&mut r, &env).unwrap();
        assert_eq!(id, 7);
        assert!(matches!(v, Ok(Value::Empty)));
        // An unreadable id ends the loop with an error.
        serialize_writer_sync(Value::Integer(3), &mut a).unwrap();
        a.flush().unwrap();
        assert!(t.join().unwrap().is_err());
    }

    #[test]
    fn unserializable_reply_becomes_error_and_stream_stays_in_sync() {
        let (mut a, t) = connect(|req, resp| {
            if req.id == 1 {
                let (_o, i) = crate::lang::pipe::streams(vec![]).unwrap();
                resp.reply(Ok(Value::TableInputStream(Arc::new(i))));
            } else {
                resp.reply(Ok(Value::from("fine")));
            }
        });
        let mut r = a.try_clone().unwrap();
        negotiate_as_initiator(&mut a, &mut r, None).unwrap();
        serialize_writer_sync(request(1).to_value(), &mut a).unwrap();
        serialize_writer_sync(request(2).to_value(), &mut a).unwrap();
        a.flush().unwrap();
        let env = Scope::create_root();
        let (id, v) = read_reply(&mut r, &env).unwrap();
        assert_eq!(id, 1);
        assert!(v.is_err());
        let (id, v) = read_reply(&mut r, &env).unwrap();
        assert_eq!(id, 2);
        assert_eq!(v.unwrap().to_string(), "fine");
        drop(a);
        drop(r);
        t.join().unwrap().unwrap();
    }

    #[test]
    fn error_reply_is_delivered() {
        let (mut a, t) = connect(|_, resp| resp.reply(command_error("nope")));
        let mut r = a.try_clone().unwrap();
        negotiate_as_initiator(&mut a, &mut r, None).unwrap();
        serialize_writer_sync(request(4).to_value(), &mut a).unwrap();
        a.flush().unwrap();
        let (id, v) = read_reply(&mut r, &Scope::create_root()).unwrap();
        assert_eq!(id, 4);
        assert!(v.is_err());
        drop(a);
        drop(r);
        t.join().unwrap().unwrap();
    }
}
