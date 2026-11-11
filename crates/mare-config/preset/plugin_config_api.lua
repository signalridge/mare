
local mare, C, apis = ...
for _, api in ipairs(apis) do
  for path, fn in pairs(api) do
    local t, last = mare, nil
    local parts = {}
    for seg in string.gmatch(path, "[^%.]+") do parts[#parts + 1] = seg end
    for i = 1, #parts - 1 do
      if not t[parts[i]] then
        if mare._config_api_undo then
          mare._config_api_undo[#mare._config_api_undo + 1] = { target = t, key = parts[i] }
        end
        t[parts[i]] = {}
      end
      t = t[parts[i]]
    end
    last = parts[#parts]
    if mare._config_api_undo then
      mare._config_api_undo[#mare._config_api_undo + 1] = { target = t, key = last, old = t[last] }
    end
    t[last] = function(...)
      if mare._config_stage and not (mare._in_config and mare._config_coroutine == coroutine.running()) then
        error('config update unavailable during config reload; retry afterwards', 2)
      end
      return fn(C, ...)
    end
  end
end
