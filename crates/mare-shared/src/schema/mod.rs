//! Offline, bounded validator for the tool JSON Schema subset (SPEC §3.2) and structured outputs.

mod budget;
mod check;
mod equal;
mod multiple_of;
mod shape;
#[cfg(test)]
mod tests;

use budget::{build_validator, validate_with_budget};
use check::{check_contract_schema, check_output_schema, check_schema, check_value};
pub use equal::{json_equal, try_json_equal};
use serde_json::Value;
pub use shape::shape_empty;

const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 10_000;
const MAX_ENUM_VALUES: usize = 128;
const MAX_VALIDATION_STEPS: usize = 50_000;
const PATTERN_BACKTRACK_LIMIT: usize = 10_000;
const STEP_BUDGET_KEYWORD: &str = "__mare_step_budget__";

/// An owned tool schema snapshot. Compilation rejects unsupported or malformed keywords.
#[derive(Clone, Debug)]
pub struct Schema(jsonschema::Validator, bool, usize);

impl Schema {
    pub fn compile(value: Value) -> Result<Self, String> {
        Self::compile_object(value, check_schema)
    }

    /// Service contracts share the tool schema subset plus scalar bounds (`minimum`, `maximum`,
    /// `minLength`, `maxLength`) so RPC parameter ranges validate at the schema boundary without
    /// expanding LLM tool declarations.
    pub fn compile_contract(value: Value) -> Result<Self, String> {
        Self::compile_object(value, check_contract_schema)
    }

    fn compile_object(
        value: Value,
        checker: fn(&Value, &str, usize, &mut usize) -> Result<(), String>,
    ) -> Result<Self, String> {
        let is_object_root = value.get("type") == Some(&Value::String("object".into()));
        let mut schema = Self::compile_value_with(value, checker)?;
        if !is_object_root {
            return Err("$: root schema must have type object".into());
        }
        schema.1 = true;
        Ok(schema)
    }

    /// A canonical result may be any lossless JSON value; argument schemas remain objects.
    pub fn compile_value(value: Value) -> Result<Self, String> {
        Self::compile_value_with(value, check_schema)
    }

    pub fn compile_contract_value(value: Value) -> Result<Self, String> {
        Self::compile_value_with(value, check_contract_schema)
    }

    fn compile_value_with(
        value: Value,
        checker: fn(&Value, &str, usize, &mut usize) -> Result<(), String>,
    ) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        checker(&value, "$", 0, &mut budget)?;
        let schema_nodes = MAX_NODES - budget;
        Ok(Self(build_validator(&value, false)?, false, schema_nodes))
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        self.validate_with_node_limit(value, MAX_NODES)
    }

    /// Validate an in-process result with an explicit finite JSON-node budget.
    /// The validation-step budget scales with it; the default wire limit is unchanged.
    pub fn validate_with_node_limit(&self, value: &Value, max_nodes: usize) -> Result<(), String> {
        if self.1 && !value.is_object() {
            return Err("$: arguments must be an object".into());
        }
        let mut val_budget = max_nodes;
        check_value(value, "$", 0, &mut val_budget)?;
        let instance_nodes = max_nodes - val_budget;
        let steps = max_nodes.saturating_mul(MAX_VALIDATION_STEPS / MAX_NODES);
        validate_with_budget(&self.0, value, self.2, instance_nodes, steps)
    }
}

/// An owned structured-output JSON Schema snapshot.
#[derive(Clone, Debug)]
pub struct OutputSchema {
    value: Value,
    validator: jsonschema::Validator,
    schema_nodes: usize,
}

impl OutputSchema {
    pub fn compile(value: Value) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        if !value.is_object() {
            return Err("$: schema must be an object".into());
        }
        let mut budget = MAX_NODES;
        check_output_schema(&value, "$", &mut budget)?;
        let schema_nodes = MAX_NODES - budget;
        let validator = build_validator(&value, true)?;
        Ok(Self { value, validator, schema_nodes })
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        let mut val_budget = MAX_NODES;
        check_value(value, "$", 0, &mut val_budget)?;
        let instance_nodes = MAX_NODES - val_budget;
        validate_with_budget(&self.validator, value, self.schema_nodes, instance_nodes, MAX_VALIDATION_STEPS)
    }

    pub fn validate_json_text(&self, text: &str) -> Result<Value, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| format!("response is not valid JSON: {e}"))?;
        self.validate(&value)?;
        Ok(value)
    }
}
