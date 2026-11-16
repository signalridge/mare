-- Ported from cordis packages/loader/src/index.ts (MIT, (c) Shigma)
--
-- `require("cordis.loader")` returns the module table: `Loader` (also
-- `default`), `Entry`, `EntryGroup`, `Group`, `EntryTree`, `LocalRealm`,
-- `ModuleNotFoundError`, `EntryValidationError` and the helpers of
-- `config/utils.ts` and `config/isolate.ts`.
--
-- Deviations: see docs/deviations.md, loader section. Not ported: Node's
-- internal loader (`internal.ts`: `loader.internal` stays nil unless the host
-- installs an importer), `resolve.ts`, and `CORDIS_SHARED` in `envData`.
local cordis = require("cordis")
local utils = require("cordis.loader.utils")
local isolate = require("cordis.loader.isolate")
local treeModule = require("cordis.loader.tree")
local groupModule = require("cordis.loader.group")
local entryModule = require("cordis.loader.entry")

local Entry = entryModule.Entry
local EntryGroup = groupModule.EntryGroup
local EntryTree = treeModule.EntryTree

treeModule._bind(Entry, EntryGroup)
groupModule._bind(Entry, EntryTree)

local M = {}

local copy = utils.copy

---Get the component exported by a module (internal.ts:31-39).
function M.unwrapExports(exports)
  if exports == nil then
    return exports
  end
  if type(exports) == "table" and not cordis.class.is(exports) and exports.default ~= nil then
    return exports.default
  end
  return exports
end

local Loader = cordis.class("Loader", EntryTree)
M.Loader = Loader
M.default = Loader

function Loader:constructor(ctx)
  local Service = cordis.Service
  local Context = cordis.Context
  local FiberState = cordis.FiberState
  EntryTree.constructor(self, ctx)
  self.envData = { startTime = os.time() * 1000 }
  self.name = "loader"
  -- Node's internal ESM loader in upstream; a host may install `{ import = fn }`
  self.internal = nil

  self[Service.tracker] = {
    associate = "loader",
    property = "ctx",
    noShadow = true,
  }

  ctx.reflect:provide("loader", self, self[Service.check])

  -- the source config each entry fiber last resolved
  local sources = setmetatable({}, { __mode = "k" })

  local function ownEntry(fiber)
    local parentFiber = fiber.parent.fiber
    return fiber.entry and not (parentFiber and parentFiber.entry == fiber.entry)
  end

  -- Registered before the built-in validation listener, so validation
  -- failures can be traced to the config source. A config passed in at
  -- runtime is not written anywhere yet, so its failures are left as is.
  ctx:on("internal/config", function(fiber, next)
    if not ownEntry(fiber) then
      return next()
    end
    local ok, result = pcall(next)
    if ok then
      return result
    end
    if cordis.ValidationError.is(result) and sources[fiber] == fiber.entry.options.config then
      fiber.entry:traceValidation(result)
    end
    error(result, 0)
  end, { prepend = true })

  -- Registered after the built-in validation listener, so interpolation runs
  -- on the source config and validation sees the interpolated result.
  ctx:on("internal/config", function(fiber, next)
    local config = next()
    -- nested components inherit `entry` through the context prototype chain;
    -- only the entry's own fiber carries the entry config
    if not ownEntry(fiber) then
      return config
    end
    sources[fiber] = config
    -- a group's config is the entry list itself, which the loader mutates in
    -- place and identifies by reference
    local callback = fiber.runtime.callback
    if type(callback) == "table" and callback[EntryGroup.key] then
      return config
    end
    return utils.interpolate(fiber.ctx, config, fiber.entry.trace, { "config" })
  end)

  ctx:on("internal/commit", function(fiber, config)
    if not ownEntry(fiber) then
      return
    end
    local Config = fiber.runtime and fiber.runtime.Config
    local entry = fiber.entry
    local legacy = copy(entry.options)
    -- the receiver is kept (LD-F1)
    if type(Config) == "table" and Config.simplify ~= nil then
      entry.options.config = Config:simplify(config)
    else
      entry.options.config = config
    end
    entry.parent.tree:commit({ id = entry.options.id, group = entry.parent, options = entry.options, legacy = legacy })
  end)

  ctx:on("internal/update", function(fiber, _, next)
    if not ownEntry(fiber) then
      return next()
    end
    self:showLog(fiber.entry, "reload")
    return next()
  end, { global = true })

  ctx:on("internal/status", function(fiber)
    if not Entry.isOuter(fiber) or fiber.state ~= FiberState.UNLOADING then
      return
    end
    local entry = fiber.parent[Entry.key]
    -- dependency loss unloads the outer fiber without `entry:dispose()`;
    -- the uid check skips an outer fiber that has been replaced
    if entry.outerFiber and entry.outerFiber.uid == fiber.uid then
      entry._verdict = nil
    end
  end)

  ctx:on("internal/plugin", function(fiber)
    -- 1. set `fiber.entry`
    -- the inner fiber, not the outer one, is the entry's root
    if fiber.parent[Entry.key] and not fiber.entry and not Entry.isOuter(fiber) then
      fiber.entry = fiber.parent[Entry.key]
    end

    -- 2. handle self-dispose
    -- We only care about `ctx.fiber:dispose()`, so we need to filter out other cases.

    -- case 1: fiber is created
    if fiber.uid then
      return
    end

    -- case 2: fiber is not tracked by loader
    if not fiber.entry then
      return
    end

    -- case 3: fiber is a child component under the entry (not the entry's root fiber)
    if not ownEntry(fiber) then
      return
    end

    -- case 4: the entry's tree is being disposed
    local treeUid = fiber.entry.parent.tree.ctx.fiber.uid
    if not treeUid or treeUid == 0 then
      return
    end

    local entry = fiber.entry
    self:showLog(entry, "unload")

    -- case 5: the entry's parent is being unloaded, which takes the entry with it
    -- (the parent may still be registered, e.g. when it has lost a dependency)
    if fiber.parent.fiber.state == FiberState.UNLOADING then
      return
    end

    -- case 6: the entry is being removed by the loader (`EntryGroup:remove`
    -- unregisters it before disposing the fiber)
    if entry.parent.tree.store[entry.options.id] ~= entry then
      return
    end

    -- case 7: fiber is disposed by loader behavior through `entry:dispose()`,
    -- such as config file update, ancestor group disable, rebuild
    if entry._disposing then
      return
    end

    local legacy = copy(entry.options)
    entry.options.disabled = true
    entry._verdict = true
    entry.parent.tree:commit({ id = entry.options.id, group = entry.parent, options = entry.options, legacy = legacy })
    if entry.outerFiber then
      entry:dispose()
    end
  end)
end

function Loader:commit(_change)
  -- the root tree lives in memory only; there is nothing to persist to
end

Loader[cordis.symbols.check] = function(self)
  local Service = cordis.Service
  local config = Service[Service.resolveIntercept](self)
  if config.await and #self:getTasks() > 0 then
    return false
  end
  return true
end

function Loader:showLog(entry, type)
  local Context = cordis.Context
  if entry.options.group or not entry.parent.tree.enableLogs then
    return
  end
  local logger = self.ctx[Context.root].logger
  if logger then
    logger("loader"):info("%s component %C", type, entry.options.name)
  end
end

function Loader:locate(fiber)
  fiber = fiber or self.ctx.fiber
  while true do
    if fiber.entry then
      return fiber.entry.id
    end
    local nextFiber = fiber.parent.fiber
    if fiber == nextFiber then
      return
    end
    fiber = nextFiber
  end
end

function Loader:unwrapExports(exports)
  return M.unwrapExports(exports)
end

M.Entry = Entry
M.EntryGroup = EntryGroup
M.Group = groupModule.Group
M.EntryTree = EntryTree
M.ModuleNotFoundError = treeModule.ModuleNotFoundError
M.LocalRealm = isolate.LocalRealm
M.accessGlobal = isolate.accessGlobal
M.patchIsolate = isolate.patchIsolate
for _, name in ipairs({
  "evaluate",
  "interpolate",
  "isLuaExpr",
  "swap",
  "formatLocation",
  "formatIssue",
  "formatIssues",
  "relocate",
  "validateOptions",
  "EntryValidationError",
}) do
  M[name] = utils[name]
end

return M
