//! Dynamic HTTP route registration, listing and request matching.

use std::cell::RefCell;
use std::rc::Rc;

use mare_kernel::ServiceCallError;

use super::paths::{normalize_route_method, normalize_route_path};
use super::{MAX_ROUTES, RegisteredRoute, RouteCallback, WebRegistry, service_err};

impl WebRegistry {
    pub fn list_routes(&self) -> Vec<serde_json::Value> {
        self.routes
            .borrow()
            .iter()
            .map(|r| {
                let mut obj = serde_json::json!({
                    "route_id": r.route_id,
                    "method": r.method,
                    "path": r.path,
                });
                if let Some(sid) = r.owner_session_id.borrow().as_ref() {
                    obj["owner_session_id"] = sid.clone().into();
                }
                if let Some(p) = &r.plugin {
                    obj["plugin"] = p.clone().into();
                }
                obj
            })
            .collect()
    }

    pub fn register_route(
        &self,
        method: &str,
        path: &str,
        host_id: u64,
        owner_session_id: Rc<RefCell<Option<String>>>,
        plugin: Option<String>,
        handler: RouteCallback,
    ) -> Result<String, ServiceCallError> {
        let method = normalize_route_method(method)?;
        let path = normalize_route_path(path)?;
        let mut routes = self.routes.borrow_mut();
        if routes.len() >= MAX_ROUTES {
            return Err(service_err("route_limit_reached", "maximum number of registered HTTP routes reached"));
        }
        if routes.iter().any(|r| r.path == path && (r.method == method || r.method == "ANY" || method == "ANY")) {
            return Err(service_err("route_conflict", format!("route already registered for {method} {path}")));
        }
        let route_id = self.alloc_id("route");
        routes.push(RegisteredRoute {
            route_id: route_id.clone(),
            method,
            path,
            host_id,
            owner_session_id,
            plugin,
            handler,
        });
        Ok(route_id)
    }

    pub fn unregister_route(&self, route_id: &str) -> bool {
        let mut routes = self.routes.borrow_mut();
        let before = routes.len();
        routes.retain(|r| r.route_id != route_id);
        routes.len() != before
    }

    /// Find a dynamic route handler matching `(method, path)` (exact match wins over `ANY`).
    pub fn match_route(&self, method: &str, path: &str) -> Option<RouteCallback> {
        let routes = self.routes.borrow();
        let upper = method.to_ascii_uppercase();
        routes
            .iter()
            .find(|r| r.path == path && r.method == upper)
            .or_else(|| routes.iter().find(|r| r.path == path && r.method == "ANY"))
            .map(|r| r.handler.clone())
    }
}
