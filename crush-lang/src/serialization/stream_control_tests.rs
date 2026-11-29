use super::model;
use prost::Message;

#[test]
fn stream_control_request_rows_round_trips() {
    let msg = model::StreamControl {
        stream_id: 7,
        action: Some(model::stream_control::Action::RequestRows(16)),
    };
    let mut buf = Vec::new();
    msg.encode_length_delimited(&mut buf).unwrap();
    let decoded = model::StreamControl::decode_length_delimited(&buf[..]).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn stream_control_cancel_round_trips() {
    let msg = model::StreamControl {
        stream_id: 7,
        action: Some(model::stream_control::Action::Cancel(true)),
    };
    let mut buf = Vec::new();
    msg.encode_length_delimited(&mut buf).unwrap();
    let decoded = model::StreamControl::decode_length_delimited(&buf[..]).unwrap();
    assert_eq!(decoded, msg);
}
