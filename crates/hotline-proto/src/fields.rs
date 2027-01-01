//! The `fields!` macro.

/// A `Vec` of the fields of a transaction, in the order that they are sent.
/// Each item is a `Field` or an `Option<Field>`. A `None` adds nothing.
/// The compiler counts the items, so the list is allocated once. A list
/// of one item takes an `Option<Field>`, and `None` allocates nothing.
///
/// ```
/// use hotline_proto::{Field, FieldId, fields};
///
/// let subject: Option<&str> = None;
/// let fields = fields![
///     Field::u32(FieldId::ChatID, 1),
///     subject.map(|subject| Field::string(FieldId::ChatSubject, subject)),
/// ];
/// assert_eq!(fields, [Field::u32(FieldId::ChatID, 1)]);
/// ```
#[macro_export]
macro_rules! fields {
    ($field:expr $(,)?) => {
        match $field {
            Some(field) => vec![field],
            None => vec![],
        }
    };
    ($($field:expr),+ $(,)?) => {{
        let mut fields = Vec::with_capacity([$(stringify!($field)),+].len());
        $(fields.extend(Option::from($field));)+
        fields
    }};
}
