//! Hostile-input tests for the full pup deserializer's *element graph*: a
//! `SerializedValue` is a flat `elements` array whose entries refer to each
//! other by index, and every one of those indices (and the presence of each
//! element's own `oneof`) comes straight off the wire. Each test here feeds a
//! crafted graph that used to panic (an out-of-range index, an empty element, an
//! odd-length dict), overflow the stack (a self-referential or absurdly deep
//! chain), or deserialize "successfully" into a cyclic object graph that the
//! runtime later recurses through forever -- and checks it is now a clean error.

use super::*;
use crate::lang::serialization::model::element::Element as E;
use crate::util::identity_arc::Identity;
use std::io::Cursor;

fn el(e: E) -> Element {
    Element { element: Some(e) }
}

fn frames(root: u64, elements: Vec<Element>) -> Vec<u8> {
    let mut buf = Vec::new();
    let header = model::StreamHeader { kind: Some(model::stream_header::Kind::Value(true)) };
    write_length_delimited(&mut buf, &header).unwrap();
    write_length_delimited(&mut buf, &SerializedValue { root, elements }).unwrap();
    buf
}

fn decode(root: u64, elements: Vec<Element>) -> CrushResult<Value> {
    deserialize_reader_sync(&mut Cursor::new(frames(root, elements)), &Scope::create_root())
}

fn assert_clean_error(res: CrushResult<Value>, what: &str) {
    match res {
        Err(e) => assert!(!e.message().is_empty(), "{}: empty error message", what),
        Ok(v) => panic!("{}: expected a clean error, got a {}", what, v.value_type()),
    }
}

fn simple_type(kind: model::r#type::SimpleTypeKind) -> Element {
    el(E::Type(model::Type { r#type: Some(model::r#type::Type::SimpleType(kind as i32)) }))
}

fn string(s: &str) -> Element {
    el(E::String(s.to_string()))
}

fn block_scope(parent: Option<u64>, calling: Option<u64>, uses: Vec<u64>) -> Element {
    el(E::UserScope(model::Scope {
        parent: Some(match parent {
            Some(p) => model::scope::Parent::ParentValue(p),
            None => model::scope::Parent::HasParent(false),
        }),
        calling: Some(match calling {
            Some(c) => model::scope::Calling::CallingValue(c),
            None => model::scope::Calling::HasCalling(false),
        }),
        uses,
        members: vec![],
        scope_type: 4,
        source: Some(model::scope::Source::HasSource(false)),
        is_stopped: false,
        is_readonly: false,
        return_value: None,
        name: Some(model::scope::Name::HasName(false)),
        description: Some(model::scope::Description::HasDescription(false)),
    }))
}

fn struct_el(class: Option<u64>, members: Vec<u64>) -> Element {
    el(E::Struct(model::Struct {
        class: class.map(model::r#struct::Class::ClassValue),
        members,
        kind: None,
    }))
}

/// A class element (no declared fields or pattern), itself linked to `class`.
fn class_el(class: Option<u64>, members: Vec<u64>) -> Element {
    el(E::Struct(model::Struct {
        class: class.map(model::r#struct::Class::ClassValue),
        members,
        kind: Some(model::r#struct::Kind::ClassKind(model::ClassKind::default())),
    }))
}

/// A class with the given members and no declared fields.
fn class(members: Vec<(impl Into<AnyStr>, Value)>) -> Struct {
    class_with_fields(members, &[])
}

/// A class with the given members and declared fields (of any type).
fn class_with_fields(members: Vec<(impl Into<AnyStr>, Value)>, fields: &[&'static str]) -> Struct {
    Struct::new_class(
        members,
        fields.iter().map(|f| crate::lang::data::table::ColumnType::new(f, ValueType::Any, "")).collect(),
    )
    .unwrap()
}

// --- out-of-range indices and empty elements ---------------------------------

#[test]
fn root_index_past_the_end_is_a_clean_error() {
    assert_clean_error(decode(0, vec![]), "empty elements");
    assert_clean_error(decode(7, vec![string("x")]), "root past the end");
    assert_clean_error(decode(u64::MAX, vec![string("x")]), "root u64::MAX");
}

#[test]
fn an_element_with_no_content_is_a_clean_error() {
    assert_clean_error(decode(0, vec![Element { element: None }]), "empty root element");
}

#[test]
fn struct_member_index_past_the_end_is_a_clean_error() {
    assert_clean_error(decode(0, vec![struct_el(None, vec![99])]), "member index");
}

#[test]
fn struct_member_pointing_at_an_empty_element_is_a_clean_error() {
    assert_clean_error(
        decode(0, vec![struct_el(None, vec![1]), Element { element: None }]),
        "empty member element",
    );
}

#[test]
fn struct_member_name_and_value_indices_past_the_end_are_clean_errors() {
    let member = |name, value| el(E::Member(model::Member { name, value, declared_type: None }));
    assert_clean_error(decode(0, vec![struct_el(None, vec![1]), member(50, 2), string("v")]), "name");
    assert_clean_error(decode(0, vec![struct_el(None, vec![1]), member(2, 50), string("n")]), "value");
}

#[test]
fn struct_class_index_past_the_end_is_a_clean_error() {
    assert_clean_error(decode(0, vec![struct_el(Some(42), vec![])]), "class index");
}

#[test]
fn list_with_out_of_range_element_type_or_element_is_a_clean_error() {
    use model::r#type::SimpleTypeKind;
    let list = |element_type, elements| el(E::List(model::List { element_type, elements }));
    assert_clean_error(decode(0, vec![list(9, vec![])]), "list element_type");
    assert_clean_error(
        decode(0, vec![list(1, vec![9]), simple_type(SimpleTypeKind::Any)]),
        "list element",
    );
}

#[test]
fn dict_with_an_odd_number_of_key_value_indices_is_a_clean_error() {
    use model::r#type::SimpleTypeKind;
    assert_clean_error(
        decode(
            0,
            vec![
                el(E::Dict(model::Dict { key_type: 1, value_type: 1, elements: vec![2] })),
                simple_type(SimpleTypeKind::Any),
                string("lonely key"),
            ],
        ),
        "odd dict",
    );
}

#[test]
fn dict_with_out_of_range_types_or_entries_is_a_clean_error() {
    use model::r#type::SimpleTypeKind;
    let dict = |key_type, value_type, elements| {
        el(E::Dict(model::Dict { key_type, value_type, elements }))
    };
    assert_clean_error(decode(0, vec![dict(9, 9, vec![])]), "dict types");
    assert_clean_error(
        decode(0, vec![dict(1, 1, vec![9, 9]), simple_type(SimpleTypeKind::Any)]),
        "dict entries",
    );
}

#[test]
fn type_element_with_out_of_range_nested_types_is_a_clean_error() {
    let ty = |t| el(E::Type(model::Type { r#type: Some(t) }));
    assert_clean_error(
        decode(0, vec![ty(model::r#type::Type::ListType(model::ListType { element_type: 9 }))]),
        "list type",
    );
    assert_clean_error(
        decode(0, vec![ty(model::r#type::Type::DictType(model::DictType { key_type: 9, value_type: 9 }))]),
        "dict type",
    );
    assert_clean_error(
        decode(0, vec![ty(model::r#type::Type::OneOf(model::OneOf { types: vec![9] }))]),
        "one_of type",
    );
    assert_clean_error(
        decode(0, vec![ty(model::r#type::Type::TableType(model::TableType { column_types: vec![9] }))]),
        "table type",
    );
}

#[test]
fn table_with_out_of_range_column_type_or_row_is_a_clean_error() {
    let table = |column_types, rows| el(E::Table(model::Table { column_types, rows }));
    assert_clean_error(decode(0, vec![table(vec![9], vec![])]), "table column");
    assert_clean_error(decode(0, vec![table(vec![], vec![9])]), "table row");
    assert_clean_error(
        decode(0, vec![table(vec![], vec![1]), el(E::Row(model::Row { cells: vec![9] }))]),
        "row cell",
    );
    assert_clean_error(
        decode(
            0,
            vec![
                table(vec![1], vec![]),
                el(E::ColumnType(model::ColumnType { name: 9, r#type: 9, format: 0 })),
            ],
        ),
        "column type fields",
    );
}

/// A row whose width disagrees with its table's columns: downstream builtins
/// (`select`, `sort`, `group`, ...) index `row.cells()[column]` directly, so this
/// has to be rejected at the wire boundary or it panics later instead.
#[test]
fn table_row_whose_width_disagrees_with_its_columns_is_a_clean_error() {
    use model::r#type::SimpleTypeKind;
    assert_clean_error(
        decode(
            0,
            vec![
                el(E::Table(model::Table { column_types: vec![1], rows: vec![4] })),
                el(E::ColumnType(model::ColumnType { name: 2, r#type: 3, format: 0 })),
                string("n"),
                simple_type(SimpleTypeKind::Integer),
                el(E::Row(model::Row { cells: vec![] })),
            ],
        ),
        "narrow row",
    );
}

#[test]
fn scope_and_command_indices_past_the_end_are_clean_errors() {
    assert_clean_error(decode(0, vec![block_scope(Some(9), None, vec![])]), "scope parent");
    assert_clean_error(decode(0, vec![block_scope(None, Some(9), vec![])]), "scope calling");
    assert_clean_error(decode(0, vec![block_scope(None, None, vec![9])]), "scope uses");
    assert_clean_error(decode(0, vec![el(E::InternalScope(9))]), "internal scope path");
    assert_clean_error(decode(0, vec![el(E::Command(9))]), "command path");
    assert_clean_error(
        decode(0, vec![el(E::BoundCommand(model::BoundCommand { this: 9, command: 9 }))]),
        "bound command",
    );
}

#[test]
fn closure_with_out_of_range_env_is_a_clean_error() {
    assert_clean_error(
        decode(
            0,
            vec![el(E::Closure(model::Closure {
                job_definitions: vec![],
                closure_type: Some(model::closure::ClosureType::Block(true)),
                env: 9,
                source: 9,
                mixin_method: false,
            }))],
        ),
        "closure env",
    );
}

// --- Source locations -----------------------------------------------------------

fn source_frames(string_el: Element, start: u64, end: u64) -> Vec<Element> {
    // A scope whose `Command` scope type carries a source -- the shortest path
    // from a top-level value to a `Source::deserialize` call.
    vec![
        el(E::UserScope(model::Scope {
            parent: Some(model::scope::Parent::HasParent(false)),
            calling: Some(model::scope::Calling::HasCalling(false)),
            uses: vec![],
            members: vec![],
            scope_type: 1,
            source: Some(model::scope::Source::SourceValue(1)),
            is_stopped: false,
            is_readonly: false,
            return_value: None,
            name: Some(model::scope::Name::HasName(false)),
            description: Some(model::scope::Description::HasDescription(false)),
        })),
        el(E::Source(model::Source {
            string: 2,
            location: 3,
            replacement: Some(model::source::Replacement::HasReplacement(false)),
            source_type: Some(model::source::SourceType::Input(true)),
        })),
        string_el,
        el(E::Location(model::Location { start, end })),
    ]
}

/// `Source` slices its own string by its location (`line_number`, `text`, error
/// traces), so a location outside the string -- or splitting a UTF-8 character --
/// must be rejected when the source is read, not panic when it is first shown.
#[test]
fn source_location_outside_its_string_is_a_clean_error() {
    assert_clean_error(decode(0, source_frames(string("abc"), 0, 99)), "end past string");
    assert_clean_error(decode(0, source_frames(string("abc"), 5, 6)), "start past string");
    assert_clean_error(decode(0, source_frames(string("abc"), 2, 1)), "start after end");
    assert_clean_error(decode(0, source_frames(string("åäö"), 1, 2)), "not a char boundary");
}

#[test]
fn source_with_in_range_location_still_deserializes() {
    assert!(decode(0, source_frames(string("åäö"), 2, 4)).is_ok());
}

// --- self-referential / cyclic / absurdly deep graphs ----------------------------

/// A `list_type` whose element type is itself: `ValueType::deserialize` has no
/// cache to short-circuit on, so this used to recurse until the stack overflowed.
#[test]
fn self_referential_list_type_is_a_clean_error() {
    assert_clean_error(
        decode(
            0,
            vec![el(E::Type(model::Type {
                r#type: Some(model::r#type::Type::ListType(model::ListType { element_type: 0 })),
            }))],
        ),
        "self-referential list type",
    );
}

/// A table type whose column's own cell type is the table type again --
/// `ValueType` -> `ColumnType` -> `ValueType` with no cache in between.
#[test]
fn table_type_cycling_through_its_column_type_is_a_clean_error() {
    assert_clean_error(
        decode(
            0,
            vec![
                el(E::Type(model::Type {
                    r#type: Some(model::r#type::Type::TableType(model::TableType { column_types: vec![1] })),
                })),
                el(E::ColumnType(model::ColumnType { name: 2, r#type: 0, format: 0 })),
                string("c"),
            ],
        ),
        "table type cycle",
    );
}

/// A bound command whose own `command` index is itself -- `CrushCommand`s aren't
/// cached during deserialization either.
#[test]
fn self_referential_bound_command_is_a_clean_error() {
    assert_clean_error(
        decode(0, vec![el(E::BoundCommand(model::BoundCommand { this: 0, command: 0 }))]),
        "self-referential bound command",
    );
}

/// Ten thousand nested, distinct lists -- no cycle at all, just deeper than any
/// stack can recurse through.
#[test]
fn absurdly_deep_acyclic_nesting_is_a_clean_error() {
    use model::r#type::SimpleTypeKind;
    let n = 10_000u64;
    let mut elements = vec![simple_type(SimpleTypeKind::Any)];
    for i in 0..n {
        let inner = if i == 0 { vec![] } else { vec![i] };
        elements.push(el(E::List(model::List { element_type: 0, elements: inner })));
    }
    assert_clean_error(decode(n, elements), "deep lists");
}

/// Nesting just under the serializer's cap -- far deeper than any real value
/// needs -- must still round-trip: the depth guard has to leave room for honest
/// data, and whatever pup writes it must be able to read back.
#[test]
fn nesting_just_under_the_cap_still_round_trips() {
    let mut value = Value::from(1i128);
    for _ in 0..MAX_SERIALIZATION_DEPTH - 8 {
        value = Value::List(Arc::new(List::new(ValueType::Any, [value])));
    }
    let mut buf = Vec::new();
    serialize_writer_sync(value.clone(), &mut buf).unwrap();
    let back = deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()).unwrap();
    assert!(back == value);
}

/// Nested structs used to count twice per level (once for the `Value`, once for
/// the `Struct` inside it), so 32 levels of JSON objects -- `$json.from` output
/// piped through pup -- were rejected. One level each, they now round-trip right
/// up to the cap.
#[test]
fn nested_structs_just_under_the_cap_still_round_trip() {
    let mut value = Value::from(1i128);
    for _ in 0..MAX_SERIALIZATION_DEPTH - 8 {
        value = Value::Struct(Struct::new(vec![("a", value)], None));
    }
    let mut buf = Vec::new();
    serialize_writer_sync(value.clone(), &mut buf).unwrap();
    let mut back = deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()).unwrap();
    let mut levels = 0;
    while let Value::Struct(s) = back {
        back = s.get("a").unwrap();
        levels += 1;
    }
    assert_eq!(levels, MAX_SERIALIZATION_DEPTH - 8);
}

/// Past the cap, serialization itself refuses -- cleanly, rather than writing
/// something the reading side would then reject (or overflowing its own stack).
#[test]
fn serializing_past_the_cap_is_a_clean_error() {
    let mut value = Value::from(1i128);
    for _ in 0..MAX_SERIALIZATION_DEPTH + 1 {
        value = Value::Struct(Struct::new(vec![("a", value)], None));
    }
    let mut buf = Vec::new();
    match serialize_writer_sync(value, &mut buf) {
        Err(e) => assert!(!e.message().contains("Corrupt"), "{}", e.message()),
        Ok(()) => panic!("an over-deep value was serialized"),
    }
}

/// Same for a scope chain: crafted (scopes can't be built standalone here), each
/// already cached when the next links to it, then walked by `Scope::get`.
#[test]
fn scope_chain_at_the_link_cap_is_accepted_and_walkable() {
    let n = MAX_LINK_DEPTH as u64;
    let mut elements = vec![
        el(E::List(model::List { element_type: 1, elements: (2..2 + n).collect() })),
        simple_type(model::r#type::SimpleTypeKind::Any),
    ];
    for i in 0..n {
        let idx = 2 + i;
        elements.push(block_scope(if i == 0 { None } else { Some(idx - 1) }, None, vec![]));
    }
    let Ok(Value::List(l)) = decode(0, elements) else { panic!("expected the chain to be accepted") };
    let Ok(Value::Scope(s)) = l.get(l.len() - 1) else { panic!("expected a scope") };
    assert!(s.get("missing").unwrap().is_none());
}

/// A struct whose class is itself: a cycle, and not a class either.
#[test]
fn struct_that_is_its_own_class_is_a_clean_error() {
    for e in [struct_el(Some(0), vec![]), class_el(Some(0), vec![])] {
        match decode(0, vec![e]) {
            Err(_) => {}
            Ok(Value::Struct(s)) => {
                s.get("missing");
                panic!("a self-classed struct was accepted");
            }
            Ok(v) => panic!("unexpected {}", v.value_type()),
        }
    }
}

#[test]
fn struct_class_cycle_through_another_struct_is_a_clean_error() {
    match decode(0, vec![struct_el(Some(1), vec![]), struct_el(Some(0), vec![])]) {
        Err(_) => {}
        Ok(Value::Struct(s)) => {
            s.get("missing");
            panic!("a two-struct class cycle was accepted");
        }
        Ok(v) => panic!("unexpected {}", v.value_type()),
    }
}

/// A struct's class must be a class: a data struct (or mixin) on the other end of
/// the link is rejected, so member lookup can never go further than one step.
#[test]
fn struct_whose_class_is_not_a_class_is_a_clean_error() {
    assert_clean_error(decode(0, vec![struct_el(Some(1), vec![]), struct_el(None, vec![])]), "data as class");
    let mixin = el(E::Struct(model::Struct {
        class: None,
        members: vec![],
        kind: Some(model::r#struct::Kind::MixinKind(model::MixinKind::default())),
    }));
    assert_clean_error(decode(0, vec![struct_el(Some(1), vec![]), mixin]), "mixin as class");
    // An honest instance -> class link is accepted.
    let Ok(Value::Struct(s)) = decode(0, vec![struct_el(Some(1), vec![]), class_el(None, vec![])]) else {
        panic!("an instance of a class was rejected");
    };
    assert!(s.class().is_some());
}

/// Only a data struct can have a class: a class linked to a class (an inheritance
/// chain) is rejected.
#[test]
fn class_with_a_class_is_a_clean_error() {
    assert_clean_error(
        decode(0, vec![struct_el(Some(1), vec![]), class_el(Some(2), vec![]), class_el(None, vec![])]),
        "class chain",
    );
}

/// An acyclic link chain far longer than any honest one, built so that no single
/// deserialization call nests deeply (each struct's class is already cached by the
/// time it is reached). Rejected at its first non-class link.
#[test]
fn absurdly_long_acyclic_struct_class_chain_is_a_clean_error() {
    let n = 100_000u64;
    // Element 0: a list of every struct, listed root-of-chain first so each one's
    // parent is already deserialized (and cached) when it is reached.
    let mut elements = vec![
        el(E::List(model::List { element_type: 1, elements: (2..2 + n).collect() })),
        simple_type(model::r#type::SimpleTypeKind::Any),
    ];
    for i in 0..n {
        let idx = 2 + i;
        elements.push(struct_el(if i == 0 { None } else { Some(idx - 1) }, vec![]));
    }
    match decode(0, elements) {
        Err(_) => {}
        Ok(Value::List(l)) => {
            if let Ok(Value::Struct(s)) = l.get(l.len() - 1) {
                s.get("missing");
            }
            panic!("an absurdly long class chain was accepted");
        }
        Ok(v) => panic!("unexpected {}", v.value_type()),
    }
}

/// A class instance stored in a mutable member of its own class -- a class is
/// immutable, so that is the only way one can hold its own instance. Honest, acyclic
/// as far as links go, and must keep working.
#[test]
fn struct_member_whose_class_is_the_outer_struct_still_round_trips() {
    let holder = Struct::empty();
    let class = class_with_fields(
        vec![("greeting", Value::from("hi")), ("holder", Value::Struct(holder.clone()))],
        &["name"],
    );
    let instance = Struct::new(vec![("name", Value::from("x"))], Some(class.clone()));
    holder.set("instance", Value::Struct(instance)).unwrap();
    let mut buf = Vec::new();
    serialize_writer_sync(Value::Struct(class), &mut buf).unwrap();
    let back = match deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) {
        Ok(Value::Struct(s)) => s,
        _ => panic!("expected a struct"),
    };
    let Some(Value::Struct(holder)) = back.get("holder") else { panic!("holder lost") };
    let Some(Value::Struct(inst)) = holder.get("instance") else { panic!("instance lost") };
    assert!(inst.get("greeting") == Some(Value::from("hi")));
    assert!(inst.get("missing").is_none());
    assert_eq!(inst.class().unwrap().id(), back.id());
}

/// The trickier honest shape: an instance `a` of class `p`, while another instance
/// `c` of `p` is stored in a mutable member of `p` itself. Deserializing `a` resolves
/// its class `p`, whose member leads to `c`, whose class is `p` again -- which must
/// wait until `p` exists, and must not be mistaken for a class cycle.
#[test]
fn struct_reached_again_through_its_class_field_still_round_trips() {
    let holder = Struct::empty();
    let p = class_with_fields(
        vec![("greeting", Value::from("hi")), ("holder", Value::Struct(holder.clone()))],
        &["name"],
    );
    let a = Struct::new(vec![("name", Value::from("a"))], Some(p.clone()));
    let c = Struct::new(vec![("name", Value::from("c"))], Some(p.clone()));
    holder.set("c", Value::Struct(c)).unwrap();
    let mut buf = Vec::new();
    serialize_writer_sync(Value::Struct(a), &mut buf).unwrap();
    let back = match deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) {
        Ok(Value::Struct(s)) => s,
        Ok(v) => panic!("expected a struct, got {}", v.value_type()),
        Err(e) => panic!("honest value rejected: {}", e.message()),
    };
    let Some(Value::Struct(holder)) = back.get("holder") else { panic!("holder lost") };
    let Some(Value::Struct(c)) = holder.get("c") else { panic!("c lost") };
    assert!(c.get("name") == Some(Value::from("c")));
    assert!(c.get("greeting") == Some(Value::from("hi")));
    assert!(c.get("missing").is_none());
    assert_eq!(c.class().unwrap().id(), back.class().unwrap().id());
}

/// A class whose member is the class itself, directly: a class is immutable, so no
/// runtime class can be one, and reading it would need the class before it exists.
#[test]
fn class_that_is_its_own_member_is_a_clean_error() {
    let member = el(E::Member(model::Member { name: 1, value: 0, declared_type: None }));
    assert_clean_error(decode(0, vec![class_el(None, vec![2]), string("me"), member]), "class in itself");
    // Or holds an instance of itself, directly.
    let member = el(E::Member(model::Member { name: 1, value: 3, declared_type: None }));
    assert_clean_error(
        decode(0, vec![class_el(None, vec![2]), string("me"), member, struct_el(Some(0), vec![])]),
        "instance in its class",
    );
}

/// An instance must have exactly its class's declared fields.
#[test]
fn instance_with_an_undeclared_field_is_a_clean_error() {
    let member = el(E::Member(model::Member { name: 2, value: 2, declared_type: None }));
    assert_clean_error(
        decode(0, vec![struct_el(Some(1), vec![3]), class_el(None, vec![]), string("x"), member]),
        "undeclared field",
    );
}

fn assert_scope_rejected(elements: Vec<Element>, what: &str) {
    match decode(0, elements) {
        Err(_) => {}
        Ok(Value::Scope(s)) => {
            let _ = s.get("missing");
            panic!("{}: a cyclic scope graph was accepted", what);
        }
        Ok(v) => panic!("{}: unexpected {}", what, v.value_type()),
    }
}

#[test]
fn scope_that_is_its_own_parent_is_a_clean_error() {
    assert_scope_rejected(vec![block_scope(Some(0), None, vec![])], "own parent");
}

#[test]
fn scope_that_uses_itself_is_a_clean_error() {
    assert_scope_rejected(vec![block_scope(None, None, vec![0])], "uses itself");
}

#[test]
fn scope_parent_cycle_through_another_scope_is_a_clean_error() {
    assert_scope_rejected(
        vec![block_scope(Some(1), None, vec![]), block_scope(None, None, vec![0])],
        "parent -> uses cycle",
    );
}

#[test]
fn scope_that_is_its_own_calling_scope_is_a_clean_error() {
    assert_scope_rejected(vec![block_scope(None, Some(0), vec![])], "own calling scope");
}

#[test]
fn absurdly_long_acyclic_scope_parent_chain_is_a_clean_error() {
    let n = 100_000u64;
    let mut elements = vec![
        el(E::List(model::List { element_type: 1, elements: (2..2 + n).collect() })),
        simple_type(model::r#type::SimpleTypeKind::Any),
    ];
    for i in 0..n {
        let idx = 2 + i;
        elements.push(block_scope(if i == 0 { None } else { Some(idx - 1) }, None, vec![]));
    }
    match decode(0, elements) {
        Err(_) => {}
        Ok(Value::List(l)) => {
            if let Ok(Value::Scope(s)) = l.get(l.len() - 1) {
                let _ = s.get("missing");
            }
            panic!("an absurdly long scope chain was accepted");
        }
        Ok(v) => panic!("unexpected {}", v.value_type()),
    }
}

/// Acyclic and well within the chain-length cap, but each scope both has the
/// previous one as parent *and* uses it, so there are 2^40 paths through it. pup
/// deliberately accepts this: the runtime builds the same kind of multi-path
/// scope DAG by itself (a closure from a shallow recursion), so a cap on paths
/// only refused honest values. The cost of walking every path is
/// `Scope::get`/`do_exit`'s to fix (see todo.md), so this doesn't walk it.
#[test]
fn exponentially_branching_scope_graph_is_accepted() {
    let n = 40u64;
    let mut elements = vec![
        el(E::List(model::List { element_type: 1, elements: (2..2 + n).collect() })),
        simple_type(model::r#type::SimpleTypeKind::Any),
    ];
    for i in 0..n {
        let idx = 2 + i;
        elements.push(if i == 0 {
            block_scope(None, None, vec![])
        } else {
            block_scope(Some(idx - 1), None, vec![idx - 1])
        });
    }
    match decode(0, elements) {
        Ok(Value::List(l)) => assert_eq!(l.len(), n as usize),
        Ok(v) => panic!("unexpected {}", v.value_type()),
        Err(e) => panic!("an acyclic, short scope DAG was refused: {}", e.message()),
    }
}

// --- table streams ------------------------------------------------------------

fn table_stream_bytes(header: model::TableStreamHeader, rows: Vec<SerializedValue>) -> Vec<u8> {
    let mut buf = Vec::new();
    write_length_delimited(
        &mut buf,
        &model::StreamHeader { kind: Some(model::stream_header::Kind::Table(header)) },
    )
    .unwrap();
    for sv in rows {
        write_length_delimited(
            &mut buf,
            &model::TableStreamFrame { body: Some(model::table_stream_frame::Body::Row(sv)) },
        )
        .unwrap();
    }
    buf
}

fn one_integer_column_header() -> model::TableStreamHeader {
    model::TableStreamHeader {
        column_types: vec![0],
        elements: vec![
            el(E::ColumnType(model::ColumnType { name: 1, r#type: 2, format: 0 })),
            string("n"),
            simple_type(model::r#type::SimpleTypeKind::Integer),
        ],
    }
}

#[test]
fn table_stream_header_with_out_of_range_column_type_is_a_clean_error() {
    let header = model::TableStreamHeader { column_types: vec![5], elements: vec![] };
    let res = deserialize_reader(Cursor::new(table_stream_bytes(header, vec![])), &Scope::create_root());
    assert!(res.is_err());
}

fn drain_stream(bytes: Vec<u8>) -> Option<CrushError> {
    let Ok(Value::TableInputStream(stream)) = deserialize_reader(Cursor::new(bytes), &Scope::create_root())
    else {
        panic!("expected a table stream");
    };
    loop {
        match stream.recv() {
            Ok(_) => {}
            Err(e) if e.is_disconnected() => return None,
            Err(e) => {
                // A panic on the reader thread also surfaces as an error here (via
                // `handle.join()`), but it's still a panic -- not a clean rejection.
                assert!(!e.message().contains("panicked"), "reader thread panicked: {}", e.message());
                return Some(e);
            }
        }
    }
}

#[test]
fn table_stream_row_with_out_of_range_indices_is_a_clean_error() {
    let bad_root = SerializedValue { root: 9, elements: vec![] };
    assert!(drain_stream(table_stream_bytes(one_integer_column_header(), vec![bad_root])).is_some());
    let bad_cell = SerializedValue { root: 0, elements: vec![el(E::Row(model::Row { cells: vec![9] }))] };
    assert!(drain_stream(table_stream_bytes(one_integer_column_header(), vec![bad_cell])).is_some());
}

#[test]
fn table_stream_row_whose_width_disagrees_with_the_header_is_a_clean_error() {
    let narrow = SerializedValue { root: 0, elements: vec![el(E::Row(model::Row { cells: vec![] }))] };
    assert!(drain_stream(table_stream_bytes(one_integer_column_header(), vec![narrow])).is_some());
}

#[test]
fn table_stream_rows_of_the_right_width_still_arrive() {
    let ok = SerializedValue {
        root: 0,
        elements: vec![el(E::Row(model::Row { cells: vec![1] })), el(E::SmallInteger(7))],
    };
    assert!(drain_stream(table_stream_bytes(one_integer_column_header(), vec![ok])).is_none());
}

// --- exponential type DAGs ----------------------------------------------------

/// `n` type elements, each referring to the one before it *twice* (`shape` builds
/// one level from the previous level's index), rooted at the last one. Each level
/// is a few bytes on the wire, but deserializing it into an owned `ValueType` tree
/// unshares every reference: 2^n nodes -- gigabytes of memory by n = 24, an OOM
/// kill by n = 30.
fn type_dag(n: u64, shape: impl Fn(u64, u64) -> Vec<Element>) -> (u64, Vec<Element>) {
    let mut elements = vec![simple_type(model::r#type::SimpleTypeKind::Any), string("c")];
    let mut prev = 0u64;
    for _ in 0..n {
        let base = elements.len() as u64;
        // `shape(prev, base)` returns the level's elements (to be placed starting at
        // index `base`) with the level's own root last.
        let level = shape(prev, base);
        prev = base + level.len() as u64 - 1;
        elements.extend(level);
    }
    (prev, elements)
}

fn ty(t: model::r#type::Type) -> Element {
    el(E::Type(model::Type { r#type: Some(t) }))
}

fn assert_type_dag_rejected_quickly(name: &str, shape: impl Fn(u64, u64) -> Vec<Element>) {
    let n = std::env::var("TYPE_DAG_N").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let (root, elements) = type_dag(n, shape);
    let start = std::time::Instant::now();
    assert_clean_error(decode(root, elements), name);
    assert!(start.elapsed().as_secs() < 5, "{}: took {:?}", name, start.elapsed());
}

#[test]
fn exponential_dict_type_dag_is_a_clean_error() {
    assert_type_dag_rejected_quickly("dict_type dag", |prev, _| {
        vec![ty(model::r#type::Type::DictType(model::DictType { key_type: prev, value_type: prev }))]
    });
}

#[test]
fn exponential_one_of_type_dag_is_a_clean_error() {
    assert_type_dag_rejected_quickly("one_of dag", |prev, _| {
        vec![ty(model::r#type::Type::OneOf(model::OneOf { types: vec![prev, prev] }))]
    });
}

/// Through `ColumnType`: a table type with two columns, both the same column-type
/// element, whose cell type is the previous level.
#[test]
fn exponential_table_column_type_dag_is_a_clean_error() {
    assert_type_dag_rejected_quickly("table column dag", |prev, base| {
        let column = base;
        vec![
            el(E::ColumnType(model::ColumnType { name: 1, r#type: prev, format: 0 })),
            ty(model::r#type::Type::TableType(model::TableType { column_types: vec![column, column] })),
        ]
    });
}

/// A small shared-element DAG (2^8 nodes once unshared) stays well within the
/// budget.
#[test]
fn shared_type_elements_within_budget_still_deserialize() {
    let (root, elements) = type_dag(8, |prev, _| {
        vec![ty(model::r#type::Type::OneOf(model::OneOf { types: vec![prev, prev] }))]
    });
    assert!(decode(root, elements).is_ok());
}

// --- write/read depth symmetry with shared elements ------------------------------

/// A chain of `len` nested structs (`{next: {next: ...}}`) whose innermost one is
/// an instance of `bottom_class`.
fn chain(len: usize, bottom_class: Option<Struct>) -> Value {
    let mut node = Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), bottom_class));
    for _ in 1..len {
        node = Value::Struct(Struct::new(vec![("next", node)], None));
    }
    node
}

/// Built from ordinary struct operations only -- instances (`x_i`) of classes
/// (`q_i`) held as fields, a class (`p`) holding a linked structure:
///
/// - `q_1 .. q_k`: each holds a `chain` of length `len` whose innermost struct
///   is an instance of the next one (`q_k`'s is of nothing);
/// - the root holds instances `x_k .. x_1` of them (in that order), and is an
///   instance of `p`, which holds one more such chain, its innermost an instance of `q_1`.
///
/// The writer used to serialize members before the class: it reached each `q_i`
/// shallowly through `x_i`, finding the next one down already written -- ~`len`
/// deep. The reader resolves the class first and fills its members first, so it
/// reached `q_1` only at the bottom of `p`'s chain, `q_2` at the bottom of
/// `q_1`'s, and so on: ~`(k + 1) * len` deep. pup wrote a value it then refused
/// to read back.
fn shared_through_class_and_instances(k: usize, len: usize) -> Value {
    let mut classes: Vec<Struct> = Vec::new();
    let mut next: Option<Struct> = None;
    for _ in 0..k {
        let q = class(vec![("c", chain(len, next.clone()))]);
        classes.push(q.clone());
        next = Some(q);
    }
    // classes[0] is q_k, classes[k-1] is q_1.
    let q_1 = classes[k - 1].clone();
    // The root's fields, `x_k .. x_1`.
    let fields: Vec<&'static str> = ["x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8"][..k].to_vec();
    let p = class_with_fields(vec![("n", chain(len, Some(q_1)))], &fields);
    let members: Vec<(String, Value)> = classes
        .iter()
        .enumerate()
        .map(|(i, q)| (format!("x{}", k - i), Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), Some(q.clone())))))
        .collect();
    Value::Struct(Struct::new(members, Some(p)))
}

/// The invariant itself, on a shape whose read-side depth used to be ~5x its
/// write-side depth: pup must either refuse to write it, or read it back.
#[test]
fn whatever_pup_writes_through_shared_classes_it_can_read_back() {
    let value = shared_through_class_and_instances(4, MAX_SERIALIZATION_DEPTH / 2);
    let mut buf = Vec::new();
    if serialize_writer_sync(value, &mut buf).is_err() {
        return;
    }
    if let Err(e) = deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) {
        panic!("pup wrote a value it can't read back: {}", e.message());
    }
}

/// The same shape small enough for both sides still round-trips.
#[test]
fn shared_classes_within_the_cap_round_trip() {
    let value = shared_through_class_and_instances(4, MAX_SERIALIZATION_DEPTH / 10);
    let mut buf = Vec::new();
    serialize_writer_sync(value, &mut buf).unwrap();
    let Ok(Value::Struct(root)) = deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) else {
        panic!("expected a struct");
    };
    // x1 is an instance of q_1, so sees q_1's chain through its class.
    let Some(Value::Struct(x1)) = root.get("x1") else { panic!("x1 lost") };
    assert!(matches!(x1.get("c"), Some(Value::Struct(_))));
    assert!(matches!(root.get("n"), Some(Value::Struct(_))));
}

/// An instance of a class holding `classes` fields `n<i>`, each a chain of `len`
/// nested structs, no sharing at all.
///
/// The reader resolves the instance's class first, queuing the class's members,
/// then fills them in order. That fill used to be re-entrant (when classes could
/// form chains, across every ancestor's members): the first nested struct inside
/// the first chain found `linking` empty and drained the *rest of the shared
/// queue* -- so the second chain was filled at the bottom of the first, and so on:
/// ~`classes * len` deep on read, while the writer stays at ~`len`.
fn instance_of_class_holding_chains(classes: usize, len: usize) -> Value {
    let c = class((1..=classes).map(|i| (format!("n{}", i), chain(len, None))).collect());
    Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), Some(c)))
}

#[test]
fn instance_of_a_class_holding_cap_sized_chains_reads_back() {
    let classes = 5;
    let len = MAX_SERIALIZATION_DEPTH - 2 * classes - 8;
    let mut buf = Vec::new();
    serialize_writer_sync(instance_of_class_holding_chains(classes, len), &mut buf)
        .expect("each chain is just under the write cap, so writing must succeed");
    let back = match deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) {
        Ok(Value::Struct(s)) => s,
        Ok(v) => panic!("expected a struct, got {}", v.value_type()),
        Err(e) => panic!("pup wrote a value it can't read back: {}", e.message()),
    };
    // Every chain is there, through the class, at full length.
    for i in 1..=classes {
        let mut node = back.get(&format!("n{}", i)).expect("class field lost");
        let mut seen = 1;
        while let Value::Struct(s) = node {
            match s.get("next") {
                Some(next) => {
                    node = next;
                    seen += 1;
                }
                None => break,
            }
        }
        assert_eq!(seen, len, "chain n{} has the wrong length", i);
    }
}

// --- values that break the types their classes declare ---------------------------

/// A sentinel an honest value holds exactly once, which a test then swaps for a value
/// of the wrong type.
const SENTINEL: i128 = 424_242;

/// `value`, serialized, with the one element holding `SENTINEL` replaced by `with`.
fn tampered(value: Value, with: Element) -> Vec<u8> {
    let mut sv = build_serialized_value(value).unwrap();
    let sentinels: Vec<usize> = sv
        .elements
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(&e.element, Some(E::SmallInteger(n)) if *n as i128 == SENTINEL))
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(sentinels.len(), 1, "the value must hold the sentinel exactly once");
    sv.elements[sentinels[0]] = with;
    frames(sv.root, sv.elements)
}

fn decode_bytes(buf: Vec<u8>) -> CrushResult<Value> {
    deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root())
}

/// A clean `data_error` whose message names `name`.
fn assert_type_error(res: CrushResult<Value>, name: &str) {
    match res {
        Err(e) => {
            assert!(
                matches!(e.error_type(), crate::lang::errors::CrushErrorType::InvalidData(_)),
                "not a data error: {}",
                e.message()
            );
            assert!(e.message().contains(&format!("`{}`", name)), "doesn't name `{}`: {}", name, e.message());
        }
        Ok(v) => panic!("a value breaking its declared types was accepted: {}", v.value_type()),
    }
}

fn integer_field(name: &'static str) -> crate::lang::data::table::ColumnType {
    crate::lang::data::table::ColumnType::new(name, ValueType::Integer, "")
}

/// A class member of the wrong type: the class's pattern -- every instance's type --
/// says `integer`, while the member holds a string.
#[test]
fn class_member_of_the_wrong_type_is_a_clean_error() {
    let class = Struct::new_class(vec![("n", Value::Integer(SENTINEL))], vec![]).unwrap();
    // Honest, it reads back.
    assert!(decode_bytes(tampered(Value::Struct(class.clone()), el(E::SmallInteger(1)))).is_ok());
    assert_type_error(decode_bytes(tampered(Value::Struct(class), string("not a number"))), "n");
}

/// A list read into a typed list, or a dict into a typed dict, must declare compatible
/// element types, as the shell requires when it pushes or inserts one: a `list $any`
/// holding only integers isn't stored in a `list $(list $integer)`.
#[test]
fn container_element_with_an_incompatible_declared_type_is_a_clean_error() {
    use crate::lang::data::dict::Dict;
    use crate::lang::data::list::List;
    let integers = ValueType::List(Box::new(ValueType::Integer));
    // Built unchecked: the shell itself refuses to build these.
    let untyped = Value::List(Arc::new(List::new(ValueType::Any, [Value::Integer(1)])));
    let typed = Value::List(Arc::new(List::new(ValueType::Integer, [Value::Integer(1)])));
    let outer = |inner: Value| Value::List(Arc::new(List::new(integers.clone(), [inner])));
    assert!(decode_bytes(frames_of(outer(typed.clone()))).is_ok());
    assert!(decode_bytes(frames_of(outer(untyped.clone()))).is_err());

    let dict = |inner: Value| {
        let mut entries = ordered_map::OrderedMap::new();
        entries.insert(Value::from("a"), inner);
        Value::Dict(Arc::new(Dict::new_with_data(ValueType::String, integers.clone(), entries).unwrap()))
    };
    assert!(decode_bytes(frames_of(dict(typed))).is_ok());
    assert!(decode_bytes(frames_of(dict(untyped))).is_err());
}

/// `value`, serialized as is.
fn frames_of(value: Value) -> Vec<u8> {
    let sv = build_serialized_value(value).unwrap();
    frames(sv.root, sv.elements)
}

/// A mixin member of the wrong type: a mixin is read back with the pattern it was
/// written with, which says `integer`, while the member holds a string.
#[test]
fn mixin_member_of_the_wrong_type_is_a_clean_error() {
    let mixin = Struct::new_mixin(vec![("n", Value::Integer(SENTINEL))], vec![], vec![]).unwrap();
    assert!(decode_bytes(tampered(Value::Struct(mixin.clone()), el(E::SmallInteger(1)))).is_ok());
    assert_type_error(decode_bytes(tampered(Value::Struct(mixin), string("not a number"))), "n");
}

/// A mixin member typed by a struct whose contents are only filled in after the mixin
/// is created: its pattern is the one it was written with, not one computed from the
/// still-unfilled struct, and the member is checked against it once the whole value is
/// read.
#[test]
fn mixin_member_checked_after_its_deferred_contents_are_filled() {
    let inner = Struct::new(vec![("a", Value::Integer(SENTINEL))], None);
    let mixin = Struct::new_mixin(vec![("s", Value::Struct(inner))], vec![], vec![]).unwrap();
    let pattern = mixin.pattern_type();
    let Value::Struct(back) = decode_bytes(tampered(Value::Struct(mixin.clone()), el(E::SmallInteger(1)))).unwrap()
    else {
        panic!("expected a struct")
    };
    assert!(*back.pattern_type() == *pattern, "the mixin's pattern changed");
    assert_type_error(decode_bytes(tampered(Value::Struct(mixin), string("a"))), "s");
}

/// An instance field holding a value of a type other than its class declares.
#[test]
fn instance_field_of_the_wrong_type_is_a_clean_error() {
    let class = Struct::new_class(Vec::<(&str, Value)>::new(), vec![integer_field("x")]).unwrap();
    let instance = Struct::new(vec![("x", Value::Integer(SENTINEL))], Some(class));
    assert!(decode_bytes(tampered(Value::Struct(instance.clone()), el(E::SmallInteger(1)))).is_ok());
    assert_type_error(decode_bytes(tampered(Value::Struct(instance), string("x"))), "x");
}

/// A field default of a type other than its field's, in a class and in a mixin.
#[test]
fn field_default_of_the_wrong_type_is_a_clean_error() {
    let fields = vec![integer_field("d")];
    let pattern = Arc::new(types::struct_type::StructType::new(fields.clone()));
    let class = Struct::new_class_with_defaults(
        Vec::<(&str, Value)>::new(),
        fields.clone(),
        vec![("d".into(), Value::Integer(SENTINEL))],
        pattern,
    )
    .unwrap();
    assert!(decode_bytes(tampered(Value::Struct(class.clone()), el(E::SmallInteger(1)))).is_ok());
    assert_type_error(decode_bytes(tampered(Value::Struct(class), string("d"))), "d");

    let mixin = Struct::new_mixin_with_defaults(
        Vec::<(&str, Value)>::new(),
        fields,
        vec![("d".into(), Value::Integer(SENTINEL))],
        vec![],
        vec![],
    )
    .unwrap();
    assert!(decode_bytes(tampered(Value::Struct(mixin.clone()), el(E::SmallInteger(1)))).is_ok());
    assert_type_error(decode_bytes(tampered(Value::Struct(mixin), string("d"))), "d");
}

/// A class member typed by a struct whose contents are only filled in after the class
/// is created (a data struct's are deferred while a class is read): checked once the
/// whole value is read, so an honest one passes and a broken one is caught.
#[test]
fn class_member_checked_after_its_deferred_contents_are_filled() {
    let inner = Struct::new(vec![("a", Value::Integer(SENTINEL))], None);
    let class = Struct::new_class(vec![("s", Value::Struct(inner))], vec![]).unwrap();
    let back = decode_bytes(tampered(Value::Struct(class.clone()), el(E::SmallInteger(1)))).unwrap();
    let Value::Struct(back) = back else { panic!("expected a struct") };
    let Some(Value::Struct(s)) = back.get("s") else { panic!("member lost") };
    assert!(s.get("a") == Some(Value::Integer(1)));
    assert_type_error(decode_bytes(tampered(Value::Struct(class), string("a"))), "s");
}

/// An instance field typed `list of list of ... integer`, `DEPTH` deep, holding lists
/// that each declare the type one level down and hold the list below twice: `2^DEPTH`
/// paths, but only `DEPTH` lists. Only their declared types are compared, so it reads
/// back at once -- and a wrong element at the bottom is still refused, by the list it
/// is read into.
#[test]
fn shared_list_dag_in_an_instance_field_reads_back_in_linear_time() {
    const DEPTH: usize = 64;
    let mut list_type = ValueType::Integer;
    let mut list = Arc::new(List::new(list_type.clone(), [Value::Integer(SENTINEL)]));
    for _ in 0..DEPTH {
        list_type = ValueType::List(Box::new(list_type));
        list = Arc::new(List::new(list_type.clone(), [Value::List(list.clone()), Value::List(list.clone())]));
    }
    let class = Struct::new_class(
        Vec::<(&str, Value)>::new(),
        vec![crate::lang::data::table::ColumnType::new("l", ValueType::List(Box::new(list_type)), "")],
    )
    .unwrap();
    let instance = Struct::new(vec![("l", Value::List(list))], Some(class));
    let start = std::time::Instant::now();
    assert!(decode_bytes(tampered(Value::Struct(instance.clone()), el(E::SmallInteger(1)))).is_ok());
    assert_clean_error(decode_bytes(tampered(Value::Struct(instance), string("x"))), "string in a list of integers");
    assert!(start.elapsed().as_secs() < 5, "took {:?}", start.elapsed());
}

/// `K` classes, each declaring the field `l: list $integer` -- `K` separate, equal types
/// once read -- and an instance of each, all holding one shared `list $any` of `M`
/// integers. A `list $any` can't be stored where a `list $integer` is declared, whatever
/// it holds right now (see `ValueTypeExt::stores`), so the file is refused, naming the
/// field, without walking the list at all. Before, it was accepted after walking the list
/// once per class: `K * M` from a file of size `K + M`.
#[test]
fn many_classes_sharing_an_untyped_list_are_refused_quickly() {
    const K: usize = 400;
    const M: i128 = 100_000;
    let shared = Value::List(Arc::new(List::new(ValueType::Any, (0..M).map(Value::Integer).collect::<Vec<_>>())));
    let instances: Vec<Value> = (0..K)
        .map(|_| {
            let class = Struct::new_class(
                Vec::<(&str, Value)>::new(),
                vec![crate::lang::data::table::ColumnType::new(
                    "l",
                    ValueType::List(Box::new(ValueType::Integer)),
                    "",
                )],
            )
            .unwrap();
            Value::Struct(Struct::new_instance_unchecked(vec![shared.clone()], &class))
        })
        .collect();
    let value = Value::List(Arc::new(List::new(ValueType::Any, instances)));
    let mut buf = Vec::new();
    serialize_writer_sync(value, &mut buf).unwrap();
    let start = std::time::Instant::now();
    assert_type_error(decode_bytes(buf), "l");
    assert!(start.elapsed().as_secs() < 5, "took {:?}", start.elapsed());
}

/// An instance field typed `list $integer` holding a `list $any`, a `one_of` field
/// holding one, and a `dict $string $integer` field holding a `dict $any $any`, each
/// holding only accepted elements: refused, since `new` and field assignment refuse
/// them too -- the shell can't build such an instance, so pup doesn't read one.
#[test]
fn instance_fields_holding_untyped_containers_are_clean_errors() {
    let column = |name: &'static str, t: ValueType| crate::lang::data::table::ColumnType::new(name, t, "");
    let list_of_integers = ValueType::List(Box::new(ValueType::Integer));
    let cases: Vec<(&str, ValueType, Value)> = vec![
        (
            "l",
            list_of_integers.clone(),
            Value::List(Arc::new(List::new(ValueType::Any, [Value::Integer(1)]))),
        ),
        (
            "o",
            ValueType::one_of(vec![ValueType::Integer, list_of_integers]),
            Value::List(Arc::new(List::new(ValueType::Any, [Value::Integer(1)]))),
        ),
        ("d", ValueType::Dict(Box::new(ValueType::String), Box::new(ValueType::Integer)), {
            let d = crate::lang::data::dict::Dict::new(ValueType::Any, ValueType::Any).unwrap();
            d.insert(Value::from("a"), Value::Integer(1)).unwrap();
            Value::Dict(Arc::new(d))
        }),
    ];
    for (name, t, value) in cases {
        let class = Struct::new_class(Vec::<(&str, Value)>::new(), vec![column(name, t)]).unwrap();
        assert!(Struct::new_instance(vec![(name.into(), value.clone())], class.clone()).is_err());
        let instance = Struct::new_instance_unchecked(vec![value], &class);
        let mut buf = Vec::new();
        serialize_writer_sync(Value::Struct(instance), &mut buf).unwrap();
        assert_type_error(decode_bytes(buf), name);
    }
}

/// One broken instance among many of the same class, deep inside a list.
#[test]
fn instance_field_of_the_wrong_type_in_a_list_of_many_is_a_clean_error() {
    let class = Struct::new_class(Vec::<(&str, Value)>::new(), vec![integer_field("x")]).unwrap();
    let mut items: Vec<Value> = (0..1000)
        .map(|i| Value::Struct(Struct::new(vec![("x", Value::Integer(i))], Some(class.clone()))))
        .collect();
    items.push(Value::Struct(Struct::new(vec![("x", Value::Integer(SENTINEL))], Some(class))));
    let list = Value::List(Arc::new(List::new(ValueType::Any, items)));
    assert!(decode_bytes(tampered(list.clone(), el(E::SmallInteger(1)))).is_ok());
    assert_type_error(decode_bytes(tampered(list, string("x"))), "x");
}

/// A scope holding the variable `v` = 7, its member element carrying `declared_type`
/// (a `Type` element appended after it), or none, as a file written before declared
/// types existed.
fn scope_with_declared_variable(declared_type: Option<model::r#type::SimpleTypeKind>) -> Vec<Element> {
    let E::UserScope(mut scope) = block_scope(None, None, vec![]).element.unwrap() else {
        unreachable!()
    };
    scope.members = vec![3];
    let mut elements = vec![
        el(E::UserScope(scope)),
        string("v"),
        el(E::SmallInteger(7)),
        el(E::Member(model::Member { name: 1, value: 2, declared_type: declared_type.map(|_| 4) })),
    ];
    if let Some(kind) = declared_type {
        elements.push(simple_type(kind));
    }
    elements
}

fn decoded_scope(elements: Vec<Element>) -> Scope {
    match decode(0, elements) {
        Ok(Value::Scope(s)) => s,
        Ok(v) => panic!("expected a scope, got a {}", v.value_type()),
        Err(e) => panic!("expected a scope, got {}", e.message()),
    }
}

#[test]
fn a_variables_declared_type_is_read_back() {
    let s = decoded_scope(scope_with_declared_variable(Some(model::r#type::SimpleTypeKind::Any)));
    assert_eq!(s.declared_type_here("v").unwrap(), Some(ValueType::Any));
    // The declared type, not the value's, decides what a reassignment may be.
    s.set("v", Value::from("x")).unwrap();
}

#[test]
fn a_variable_without_a_declared_type_has_its_values() {
    let s = decoded_scope(scope_with_declared_variable(None));
    assert_eq!(s.declared_type_here("v").unwrap(), None);
    assert!(s.set("v", Value::from("x")).is_err());
    s.set("v", Value::from(8)).unwrap();
}

#[test]
fn a_variable_whose_value_is_not_of_its_declared_type_is_a_clean_error() {
    assert_clean_error(
        decode(0, scope_with_declared_variable(Some(model::r#type::SimpleTypeKind::String))),
        "value not of its declared type",
    );
}

#[test]
fn a_variables_declared_type_survives_a_round_trip() {
    let scope = { let root = Scope::create_root(); root.create_child(&root, crate::lang::state::scope::ScopeType::Block) };
    scope.redeclare("v", Value::from(1)).unwrap();
    scope.set("v", Value::from(2)).unwrap();
    scope
        .redeclare_typed("w", Value::from(1), ValueType::one_of(vec![ValueType::Integer, ValueType::String]))
        .unwrap();
    let mut buf = Vec::new();
    serialize_writer_sync(Value::Scope(scope), &mut buf).unwrap();
    let Value::Scope(back) = deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()).unwrap() else {
        panic!("expected a scope")
    };
    assert_eq!(back.declared_type_here("v").unwrap(), Some(ValueType::Integer));
    back.set("w", Value::from("x")).unwrap();
}
