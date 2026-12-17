use crate::column_type::ColumnType;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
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
#[derive(Clone, Debug, Default)]
pub struct StructType {
    // Arc so that cloning a type is O(1): the types of structs that share members would
    // otherwise be exponentially large trees once cloned (see `Struct::struct_type`).
    pub fields: Arc<Vec<ColumnType>>,
    pub instance_fields: Arc<Vec<ColumnType>>,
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
            fields: Arc::new(Vec::new()),
            instance_fields: Arc::new(Vec::new()),
        }
    }

    pub fn new(fields: Vec<ColumnType>) -> StructType {
        StructType {
            fields: Arc::new(fields),
            instance_fields: Arc::new(Vec::new()),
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

    /// The type of an instance of this type: all required fields, provided.
    pub fn instance_type(&self) -> StructType {
        StructType::new(self.required().cloned().collect())
    }
}

/// Order-insensitive equality of two field lists. Lists that are already in the same order
/// (the common case: both derived from the same struct) are compared without allocating.
/// Lists shared by `Arc` are equal without looking inside, which keeps comparing the types
/// of structs that share members linear rather than exponential.
fn same_columns(a: &Arc<Vec<ColumnType>>, b: &Arc<Vec<ColumnType>>) -> bool {
    Arc::ptr_eq(a, b) || (a.len() == b.len() && (a == b || sorted(a) == sorted(b)))
}

/// Order-insensitive hash of a field list, without sorting or allocating: each column is
/// hashed on its own and the results are combined with a commutative sum.
fn hash_columns<H: Hasher>(columns: &[ColumnType], state: &mut H) {
    let mut sum: u64 = 0;
    for c in columns {
        let mut h = DefaultHasher::new();
        c.hash(&mut h);
        sum = sum.wrapping_add(h.finish());
    }
    columns.len().hash(state);
    sum.hash(state);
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

impl PartialEq for StructType {
    fn eq(&self, other: &StructType) -> bool {
        same_columns(&self.fields, &other.fields)
            && same_columns(&self.instance_fields, &other.instance_fields)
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
