use super::model;
use prost::Message;

#[test]
fn error_and_log_messages_round_trip() {
    let err = model::Error { code: "InvalidData".into(), message: "boom".into() };
    let mut buf = Vec::new();
    err.encode(&mut buf).unwrap();
    assert_eq!(model::Error::decode(buf.as_slice()).unwrap(), err);

    let log = model::Log { message: "careful".into(), level: model::LogLevel::Warning as i32 };
    let mut buf = Vec::new();
    log.encode(&mut buf).unwrap();
    assert_eq!(model::Log::decode(buf.as_slice()).unwrap(), log);
}

#[test]
fn widened_oneofs_carry_error_and_log() {
    let frame = model::TableStreamFrame {
        body: Some(model::table_stream_frame::Body::Log(model::Log {
            message: "hi".into(),
            level: model::LogLevel::Info as i32,
        })),
    };
    let mut buf = Vec::new();
    frame.encode(&mut buf).unwrap();
    assert_eq!(model::TableStreamFrame::decode(buf.as_slice()).unwrap(), frame);

    let resp = model::NativeCommandResponse {
        outcome: Some(model::native_command_response::Outcome::Error(model::Error {
            code: "X".into(),
            message: "y".into(),
        })),
    };
    let mut buf = Vec::new();
    resp.encode(&mut buf).unwrap();
    assert_eq!(model::NativeCommandResponse::decode(buf.as_slice()).unwrap(), resp);
}
