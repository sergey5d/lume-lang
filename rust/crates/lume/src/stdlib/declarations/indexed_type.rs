use super::super::schema::*;
use crate::ast::{Item, TypeKind, TypeMember};

/// `shape Indexed[T] { item T, index Int }`: the element `zipWithIndex`
/// produces.
pub(super) fn items() -> Vec<Item> {
    let mut indexed = declaration(
        "Indexed",
        TypeKind::Record,
        vec![type_param("T")],
        vec![],
        vec![
            TypeMember::Field(field("item", ty("T"))),
            TypeMember::Field(field("index", ty("Int"))),
        ],
    );
    indexed.unpack = Some(unpack(&["item", "index"]));
    vec![Item::Type(indexed)]
}
