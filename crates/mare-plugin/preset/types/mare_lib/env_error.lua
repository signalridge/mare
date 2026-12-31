---@meta mare_lib.env_error
-- Single formatter for ENV_* transport and binding errors with model vs user wording.

---@param id string
---@param err any
---@param code? string
---@param opts? { audience?: "model"|"user", bin?: string, translate?: boolean }
---@return string
return function(id, err, code, opts) end
