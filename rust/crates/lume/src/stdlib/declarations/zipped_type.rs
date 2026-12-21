use super::super::schema::*;
use crate::ast::{Item, TypeKind, TypeMember};

/// `shape Zipped[A, B] { left A, right B }`: the element `zip` produces.
pub(super) fn items() -> Vec<Item> {
    let mut zipped = declaration(
        "Zipped",
        TypeKind::Record,
        vec![type_param("A"), type_param("B")],
        vec![],
        vec![
            TypeMember::Field(field("left", ty("A"))),
            TypeMember::Field(field("right", ty("B"))),
        ],
    );
    zipped.unpack = Some(unpack(&["left", "right"]));
    vec![Item::Type(zipped)]
}
