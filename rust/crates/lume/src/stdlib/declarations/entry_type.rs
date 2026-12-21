use super::super::schema::*;
use crate::ast::{Item, TypeKind, TypeMember};

/// `shape Entry[K, V] { key K, value V }`: one mapping of a map, yielded by
/// iteration and `entries()` and accepted by the `Map` constructor.
pub(super) fn items() -> Vec<Item> {
    let mut entry = declaration(
        "Entry",
        TypeKind::Record,
        vec![type_param("K"), type_param("V")],
        vec![],
        vec![
            TypeMember::Field(field("key", ty("K"))),
            TypeMember::Field(field("value", ty("V"))),
        ],
    );
    entry.unpack = Some(unpack(&["key", "value"]));
    vec![Item::Type(entry)]
}
