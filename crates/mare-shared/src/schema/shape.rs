//! An empty Lua table has no shape of its own: converted without a schema it is `{}`, and a
//! table marked with `mare.json.array()` is `[]`. Where a contract's schema says which one a
//! position holds, the empty value takes that shape (as Neovim's typed conversion takes `{}` for a
//! Dict, src/nvim/lua/converter.c:886-889). Positions the schema leaves open keep the encoding
//! they had. Only empty containers change; anything with content already has its shape.
use serde_json::{Map, Value};

/// Which container kinds `schema` admits at this position: (array, object).
fn admits(schema: &Value) -> (bool, bool) {
    let mut kinds = (false, false);
    let mut open = true;
    match schema.get("type") {
        Some(Value::String(kind)) => {
            open = false;
            kinds = (kind == "array", kind == "object");
        }
        Some(Value::Array(types)) => {
            open = false;
            for kind in types.iter().filter_map(Value::as_str) {
                kinds.0 |= kind == "array";
                kinds.1 |= kind == "object";
            }
        }
        _ => {}
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            let (mut array, mut object, mut any_open) = (false, false, false);
            for branch in branches {
                let (a, o) = admits(branch);
                if !a
                    && !o
                    && branch.get("type").is_none()
                    && branch.get("anyOf").is_none()
                    && branch.get("oneOf").is_none()
                {
                    any_open = true;
                }
                array |= a;
                object |= o;
            }
            if !any_open {
                kinds = if open { (array, object) } else { (kinds.0 && array, kinds.1 && object) };
                open = false;
            }
        }
    }
    if open { (false, false) } else { kinds }
}

/// The branch of an `anyOf`/`oneOf` that describes a container of this kind, for recursing.
fn branch_for(schema: &Value, array: bool) -> &Value {
    for key in ["anyOf", "oneOf"] {
        if let Some(branch) = schema.get(key).and_then(Value::as_array).and_then(|branches| {
            branches.iter().find(|branch| {
                let (a, o) = admits(branch);
                if array { a } else { o }
            })
        }) {
            return branch;
        }
    }
    schema
}

/// Give every empty container in `value` the shape `schema` declares for its position.
pub fn shape_empty(value: &mut Value, schema: &Value) {
    let (array, object) = admits(schema);
    let empty_object = matches!(value, Value::Object(map) if map.is_empty());
    let empty_array = matches!(value, Value::Array(items) if items.is_empty());
    if empty_object && array && !object {
        *value = Value::Array(Vec::new());
        return;
    }
    if empty_array && object && !array {
        *value = Value::Object(Map::new());
        return;
    }
    match value {
        Value::Object(map) => {
            let schema = branch_for(schema, false);
            let properties = schema.get("properties").and_then(Value::as_object);
            let extra = schema.get("additionalProperties").filter(|extra| extra.is_object());
            for (key, child) in map.iter_mut() {
                if let Some(child_schema) = properties.and_then(|properties| properties.get(key)).or(extra) {
                    shape_empty(child, child_schema);
                }
            }
        }
        Value::Array(items) => {
            let schema = branch_for(schema, true);
            if let Some(item_schema) = schema.get("items").filter(|items| items.is_object()) {
                for item in items {
                    shape_empty(item, item_schema);
                }
            }
        }
        _ => {}
    }
}
