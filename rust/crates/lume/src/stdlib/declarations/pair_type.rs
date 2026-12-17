use super::super::schema::*;
use crate::ast::{Item, TypeKind, TypeMember};

/// `shape Pair[A, B] { first A, second B }`: the target of `(a, b)` literals and
/// the `[A, B]` type shorthand.
pub(super) fn items() -> Vec<Item> {
    vec![Item::Type(declaration(
        "Pair",
        TypeKind::Record,
        vec![type_param("A"), type_param("B")],
        vec![],
        vec![
            TypeMember::Field(field("first", ty("A"))),
            TypeMember::Field(field("second", ty("B"))),
        ],
    ))]
}
