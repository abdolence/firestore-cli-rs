use firestore::{FirestoreExpr, FirestoreSelection, FirestoreSqlFieldName};
use std::fmt::{Display, Formatter};

/// The path of a field inside a document, written so that SQL reads the same field when it is
/// pasted into a statement: `address.city`, `` `unit-price` ``, `tags[0]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldPath(String);

impl FieldPath {
    /// The field `name` of the map this path names, or a top-level field of the document when
    /// this is the empty path.
    pub fn field(&self, name: &str) -> Self {
        let name = FirestoreSqlFieldName::from(name);
        if self.0.is_empty() {
            Self(name.to_string())
        } else {
            Self(format!("{}.{name}", self.0))
        }
    }

    /// The element at `index` of the array this path names.
    pub fn element(&self, index: usize) -> Self {
        Self(format!("{}[{index}]", self.0))
    }
}

impl Display for FieldPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The name that a row holds the value of `selection` under, or `None` when the selection has
/// neither an alias nor a column path. Firestore reads an alias as a field path, just as it reads
/// the path of a column without one.
pub fn returned_name(selection: &FirestoreSelection) -> Option<String> {
    match (&selection.alias, &selection.expr) {
        (Some(path), _) | (None, FirestoreExpr::Field(path)) => Some(top_level_name(path)),
        (None, _) => None,
    }
}

// The first name of the field path `path`, without its quotes. A dot outside backticks nests the
// value in a map of that name. Inside them, a backslash keeps the character after it, which covers
// the backtick and the backslash, the only two that the firestore crate escapes. Firestore's other
// escapes, such as `\n`, are not decoded.
fn top_level_name(path: &str) -> String {
    let Some(quoted) = path.strip_prefix('`') else {
        return path
            .split_once('.')
            .map_or(path, |(name, _)| name)
            .to_string();
    };
    let mut name = String::new();
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        match character {
            '`' => break,
            '\\' => name.extend(characters.next()),
            _ => name.push(character),
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_quotes_each_name_and_marks_array_elements_by_position() {
        let path = FieldPath::default()
            .field("order")
            .field("unit-price")
            .element(2)
            .field("it`s");

        assert_eq!(path.to_string(), "`order`.`unit-price`[2].`it``s`");
    }
}
