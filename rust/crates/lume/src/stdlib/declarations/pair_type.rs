use super::super::schema::*;
use crate::ast::{Item, TypeKind, TypeMember};

/// `shape Pair[A, B] { first A, second B }`: the target of `(a, b)` literals and
/// the `(a, b)` literal; the type is spelled `Pair[A, B]`.
pub(super) fn items() -> Vec<Item> {
    let mut pair = declaration(
        "Pair",
        TypeKind::Record,
        vec![type_param("A"), type_param("B")],
        vec![],
        vec![
            TypeMember::Field(field("first", ty("A"))),
            TypeMember::Field(field("second", ty("B"))),
        ],
    );
    pair.unpack = Some(unpack(&["first", "second"]));
    vec![Item::Type(pair)]
}
