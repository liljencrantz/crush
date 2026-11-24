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
