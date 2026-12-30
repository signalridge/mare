//! Running usage summary carried from `usage/changed` into headless `settled.usage`.

use serde_json::Value;

#[derive(Default)]
pub(crate) struct RunUsage {
    /// Latest `cost` reported by `usage/changed` (includes finished subagent runs).
    cost: Option<Value>,
    /// Latest `descendants` spend breakdown reported by `usage/changed`, if any.
    descendants: Option<Value>,
}

impl RunUsage {
    pub(crate) fn observe(&mut self, event_name: &str, payload: &Value) {
        if event_name == "usage/changed" {
            if let Some(cost) = payload.get("cost") {
                self.cost = Some(cost.clone());
            }
            self.descendants = payload.get("descendants").filter(|v| !v.is_null()).cloned();
        }
    }

    pub(crate) fn apply(&mut self, usage: &mut Option<Value>) {
        if let Some(Value::Object(u)) = usage.as_mut() {
            if let Some(cost) = self.cost.take() {
                u.insert("cost".into(), cost);
            }
            if let Some(descendants) = self.descendants.take() {
                u.insert("descendants".into(), descendants);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RunUsage;
    use serde_json::json;

    #[test]
    fn observe_and_apply_copy_cost_and_descendants() {
        let mut run = RunUsage::default();
        let descendants = json!({ "runs": 1, "requests": 2, "cost": 0.05 });
        run.observe("usage/changed", &json!({ "cost": 0.08, "descendants": descendants }));
        let mut usage = Some(json!({ "input": 10, "output": 5 }));
        run.apply(&mut usage);
        assert_eq!(usage.as_ref().unwrap()["cost"], json!(0.08));
        assert_eq!(usage.as_ref().unwrap()["descendants"], descendants);
    }

    #[test]
    fn observe_replaces_stale_descendants_when_absent_or_null() {
        let mut run = RunUsage::default();
        run.observe("usage/changed", &json!({ "cost": 0.08, "descendants": { "runs": 1 } }));
        run.observe("usage/changed", &json!({ "cost": 0.01 }));
        let mut usage = Some(json!({ "input": 10 }));
        run.apply(&mut usage);
        assert_eq!(usage.as_ref().unwrap()["cost"], json!(0.01));
        assert!(usage.as_ref().unwrap().get("descendants").is_none());
    }
}
