use crate::column_type::ColumnType;
use crate::value_type::ValueType;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

/// The signature of a struct type: the fields a struct of this type is required to have.
///
/// `fields` are the members a value of this type itself provides. `instance_fields` are
/// only *required* of a compatible value, never provided by this type -- a class lists the
/// fields its instances must have here, so `instance_type()` (every instance's own type)
/// is `fields` followed by `instance_fields`.
///
/// Equality, hashing and ordering ignore field order: each list is compared as if sorted by
/// `ColumnType`'s own ordering (by name first).
///
/// A struct type is always shared through `ValueType::Struct(Arc<StructType>)`, so cloning
/// a `ValueType` never copies one: the types of structs that share members would
/// otherwise be exponentially large trees once cloned (see `Struct::struct_type`). The
/// comparisons below rely on that sharing too, short-circuiting and memoizing by address.
#[derive(Clone, Debug, Default)]
pub struct StructType {
    pub fields: Vec<ColumnType>,
    pub instance_fields: Vec<ColumnType>,
}

fn sorted(columns: &[ColumnType]) -> Vec<&ColumnType> {
    let mut res: Vec<&ColumnType> = columns.iter().collect();
    res.sort();
    res
}

impl StructType {
    /// The struct type with no fields at all -- the type of `$struct`. Since it requires
    /// nothing, every struct is compatible with it.
    pub fn empty() -> StructType {
        StructType {
            fields: Vec::new(),
            instance_fields: Vec::new(),
        }
    }

    pub fn new(fields: Vec<ColumnType>) -> StructType {
        StructType {
            fields,
            instance_fields: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.instance_fields.is_empty()
    }

    /// Every field a compatible struct must have: `fields`, then `instance_fields`.
    pub fn required(&self) -> impl Iterator<Item = &ColumnType> {
        self.fields.iter().chain(self.instance_fields.iter())
    }

    /// The provided field named `name`. Only searches `fields`, never `instance_fields`.
    pub fn field(&self, name: &str) -> Option<&ColumnType> {
        self.fields.iter().find(|c| c.name() == name)
    }

    /// The type of an instance of this type: all required fields, provided. A type with no
    /// `instance_fields` already is that type, and is returned itself rather than copied.
    pub fn instance_type(self: &Arc<StructType>) -> Arc<StructType> {
        if self.instance_fields.is_empty() {
            self.clone()
        } else {
            Arc::new(StructType::new(self.required().cloned().collect()))
        }
    }
}

/// Order-insensitive equality of two field lists. Lists that are already in the same order
/// (the common case: both derived from the same struct) are compared without allocating.
/// (Struct types shared by `Arc` are equal without looking inside -- see `StructType::eq` --
/// which keeps comparing the types of structs that share members linear rather than
/// exponential.)
fn same_columns(a: &[ColumnType], b: &[ColumnType]) -> bool {
    a.len() == b.len()
        && (a == b
            // Only worth a second, sorted attempt if the names are in a different
            // order; when they line up, the ordered comparison was already decisive
            // (and redoing it would make a failure on a shared DAG exponential).
            || (a.iter().zip(b.iter()).any(|(x, y)| x.name() != y.name())
                && sorted(a) == sorted(b)))
}

/// Order-insensitive hash of a field list, without sorting or allocating: each column is
/// hashed on its own and the results are combined with a commutative sum.
///
/// A field's type is hashed only down to the next struct type (`shallow_hash`): hashing
/// a nested struct's fields too would walk every path through structs that share
/// members, which is exponential in their depth. Equal types still hash equally, which
/// is all `Hash` requires.
fn hash_columns<H: Hasher>(columns: &[ColumnType], state: &mut H) {
    let mut sum: u64 = 0;
    for c in columns {
        let mut h = DefaultHasher::new();
        c.name().hash(&mut h);
        c.format.hash(&mut h);
        shallow_hash(&c.cell_type, &mut h);
        sum = sum.wrapping_add(h.finish());
    }
    columns.len().hash(state);
    sum.hash(state);
}

/// Hashes `value_type` consistently with its `Eq`, except that a struct type nested in it
/// contributes only the fact that it is a struct.
fn shallow_hash<H: Hasher>(value_type: &ValueType, state: &mut H) {
    std::mem::discriminant(value_type).hash(state);
    match value_type {
        ValueType::Struct(_) => {}
        ValueType::List(t) => shallow_hash(t, state),
        ValueType::Dict(k, v) => {
            shallow_hash(k, state);
            shallow_hash(v, state);
        }
        ValueType::OneOf(types) => {
            types.len().hash(state);
            for t in types.iter() {
                shallow_hash(t, state);
            }
        }
        ValueType::Table(columns)
        | ValueType::TableInputStream(columns)
        | ValueType::TableOutputStream(columns) => {
            columns.len().hash(state);
            for c in columns.iter() {
                c.name().hash(state);
                c.format.hash(state);
                shallow_hash(&c.cell_type, state);
            }
        }
        _ => {}
    }
}

fn is_sorted(columns: &[ColumnType]) -> bool {
    columns.windows(2).all(|w| w[0] <= w[1])
}

/// Compares two field lists as if both were sorted; only allocates for a list that isn't
/// already sorted.
fn cmp_columns(a: &[ColumnType], b: &[ColumnType]) -> Ordering {
    if is_sorted(a) && is_sorted(b) {
        a.cmp(b)
    } else {
        sorted(a).cmp(&sorted(b))
    }
}

type EqKey = (usize, usize);

struct EqMemo {
    depth: usize,
    // Pairs of struct types (by address: that of their shared `Arc` allocation, which stays
    // put while the outermost comparison borrows them) already found equal during the
    // outermost comparison in progress. Only `true` results are recorded, so a failed attempt (the
    // ordered comparison before the sorted fallback) can't poison a later one.
    equal: HashSet<EqKey>,
}

thread_local! {
    static EQ_MEMO: RefCell<EqMemo> = RefCell::new(EqMemo { depth: 0, equal: HashSet::new() });
}

impl PartialEq for StructType {
    /// Linear in the number of distinct struct types even when two types were derived
    /// independently from the same DAG of shared structs: pairs already found equal are
    /// remembered for the duration of the outermost comparison.
    /// The very same type (one `Arc` shared by both sides) is equal without looking inside.
    fn eq(&self, other: &StructType) -> bool {
        if std::ptr::eq(self, other) {
            return true;
        }
        let key = (self as *const StructType as usize, other as *const StructType as usize);
        if EQ_MEMO.with(|m| m.borrow().equal.contains(&key)) {
            return true;
        }
        EQ_MEMO.with(|m| m.borrow_mut().depth += 1);
        let res = same_columns(&self.fields, &other.fields)
            && same_columns(&self.instance_fields, &other.instance_fields);
        EQ_MEMO.with(|m| {
            let mut m = m.borrow_mut();
            m.depth -= 1;
            if res {
                m.equal.insert(key);
            }
            if m.depth == 0 {
                m.equal.clear();
            }
        });
        res
    }
}

impl Eq for StructType {}

impl Hash for StructType {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_columns(&self.fields, state);
        hash_columns(&self.instance_fields, state);
    }
}

impl PartialOrd for StructType {
    fn partial_cmp(&self, other: &StructType) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StructType {
    fn cmp(&self, other: &StructType) -> Ordering {
        cmp_columns(&self.fields, &other.fields)
            .then_with(|| cmp_columns(&self.instance_fields, &other.instance_fields))
    }
}
