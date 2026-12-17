use crate::column_type::ColumnType;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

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
    pub const fn empty() -> StructType {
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

    /// The type of an instance of this type: all required fields, provided.
    pub fn instance_type(&self) -> StructType {
        StructType::new(self.required().cloned().collect())
    }
}

impl PartialEq for StructType {
    fn eq(&self, other: &StructType) -> bool {
        self.fields.len() == other.fields.len()
            && self.instance_fields.len() == other.instance_fields.len()
            && sorted(&self.fields) == sorted(&other.fields)
            && sorted(&self.instance_fields) == sorted(&other.instance_fields)
    }
}

impl Eq for StructType {}

impl Hash for StructType {
    fn hash<H: Hasher>(&self, state: &mut H) {
        sorted(&self.fields).hash(state);
        sorted(&self.instance_fields).hash(state);
    }
}

impl PartialOrd for StructType {
    fn partial_cmp(&self, other: &StructType) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StructType {
    fn cmp(&self, other: &StructType) -> Ordering {
        sorted(&self.fields)
            .cmp(&sorted(&other.fields))
            .then_with(|| sorted(&self.instance_fields).cmp(&sorted(&other.instance_fields)))
    }
}
