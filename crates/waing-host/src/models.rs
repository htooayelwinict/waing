//! The application supplies the bundled Python-compatible model list.
pub use waing_core::models::*;

pub fn catalog() -> Vec<Model> {
    type Group = std::collections::BTreeMap<String, Model>;
    let data: std::collections::BTreeMap<String, Group> =
        serde_json::from_str(include_str!("../../waing-ai/src/models/builtin_models.json"))
            .expect("shipped catalog");
    data.into_values().flat_map(Group::into_values).collect()
}
