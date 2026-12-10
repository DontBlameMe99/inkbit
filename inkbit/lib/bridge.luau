--!nonstrict

local M = {}

local BIN = noctalia.pluginDir() .. "/inkbit-helper"
local DATA_DIR = noctalia.pluginDataDir() or noctalia.pluginDir()
local RUNTIME_ID = (tostring({}):gsub("[^%w_%-]", "_"))
local SPOOL_DIR = DATA_DIR .. "/.noctalia-rs/spool"
local REQUEST_DIR = nil
local STATE_KEY = "inkbit.state"


local ROOTS = {
  noctalia = noctalia,
  barWidget = barWidget,
  desktopWidget = desktopWidget,
  shortcut = shortcut,
  panel = panel,
  launcher = launcher,
  layer = layer,
  ui = ui,
}

local COLOR_ROLES = {
  "primary",
  "on_primary",
  "primary_container",
  "on_primary_container",
  "secondary",
  "on_secondary",
  "secondary_container",
  "on_secondary_container",
  "tertiary",
  "on_tertiary",
  "tertiary_container",
  "on_tertiary_container",
  "error",
  "on_error",
  "error_container",
  "on_error_container",
  "surface",
  "on_surface",
  "on_surface_variant",
  "surface_container_low",
  "surface_container",
  "surface_container_high",
  "surface_container_highest",
  "outline_variant",
  "shadow",
  "scrim",
  "hover",
  "on_hover",
}

local SETTING_PATHS = {
  "shell.time_format",
  "shell.date_format",
  "shell.offline_mode",
  "shell.lang",
  "shell.language",
  "shell.corner_radius_scale",
  "shell.show_close_buttons",
  "general.language",
  "bar",
  "bar.order",
  "widget",
  "desktop_widgets",
  "desktop_widgets.widget",
  "theme.source",
  "theme.pure_black_dark",
  "theme.wallpaper_scheme",
  "system.monitor.network_poll_seconds",
}

M.entry = "unknown"
M.config = {}
M.state = {}
M.host = {}
local function safeName(value)
  return (tostring(value):gsub("[^%w_%.%-]", "_"))
end
M.last_query = nil

local boot = nil
local fixed_host = nil
local fixed_sent = false
local sequence = 0
local pending = {}
local stream_started = false
local handles = {}
local timer_base_ms = 1000
local timer_tick_ms = 1000
local timer_last_now = nil
local timers = {}
local cancelled = {}
local due_handles = {}
local function apply_tick(ms)
  if ms < 16 then ms = 16 end
  if ms ~= timer_tick_ms then
    timer_tick_ms = ms
    noctalia.setUpdateInterval(ms)
  end
end
local function schedule_timers()
  local now = noctalia.nowMs() or 0
  local next_ms = nil
  for _, timer in pairs(timers) do
    local remaining = timer.at - now
    if remaining < 0 then remaining = 0 end
    if next_ms == nil or remaining < next_ms then next_ms = remaining end
  end
  local target = timer_base_ms
  if next_ms ~= nil and next_ms < target then target = next_ms end
  apply_tick(target)
end
local function timer_tick()
  local now = noctalia.nowMs() or 0
  if timer_last_now == now then return end
  timer_last_now = now
  local due = {}
  for handle, timer in pairs(timers) do
    if now >= timer.at then
      due[#due + 1] = { handle, timer.callback }
      due_handles[handle] = true
      if timer.every and timer.every > 0 then
        local missed = math.floor((now - timer.at) / timer.every) + 1
        timer.at = timer.at + missed * timer.every
      else
        timers[handle] = nil
      end
    end
  end
  table.sort(due, function(left, right) return left[1] < right[1] end)
  for _, item in ipairs(due) do
    if cancelled[item[1]] then
      cancelled[item[1]] = nil
    else
      local ok, err = pcall(item[2])
      if not ok then
        noctalia.log("noctalia bridge: timer callback failed: " .. tostring(err))
      end
    end
    due_handles[item[1]] = nil
    cancelled[item[1]] = nil
  end
  schedule_timers()
end
local function timer_base(ms)
  timer_base_ms = ms
  schedule_timers()
end
local function timer_start(handle, ms, callback, every)
  if type(ms) ~= "number" or ms % 1 ~= 0 or ms < 0
      or ms > 9007199254740992 then
    noctalia.log("noctalia bridge: invalid timer delay")
    return
  end
  if type(callback) ~= "function" or (every and ms == 0) then
    noctalia.log("noctalia bridge: invalid timer callback")
    return
  end
  timers[handle] = {
    at = (noctalia.nowMs() or 0) + ms,
    every = every and ms or nil,
    callback = callback,
  }
  schedule_timers()
end
local function timer_cancel(handle)
  if due_handles[handle] then
    cancelled[handle] = true
  end
  timers[handle] = nil
  schedule_timers()
end
local function hexDecode(text)
  return (string.gsub(text or "", "%x%x", function(pair)
    return string.char(tonumber(pair, 16) or 0)
  end))
end

local function hexEncode(value)
  return (string.gsub(value, ".", function(byte)
    return string.format("%02x", string.byte(byte))
  end))
end

local function isBinary(value)
  if type(value) ~= "string" then return false end
  if not string.find(value, "[\128-\255]") then return false end
  local ok, length = pcall(utf8.len, value)
  return not ok or length == nil
end

local function encodeBytes(value)
  if isBinary(value) then
    return { __noctalia_rs_bytes = hexEncode(value) }
  end
  if type(value) ~= "table" then return value end
  local out = {}
  for key, item in pairs(value) do
    out[key] = encodeBytes(item)
  end
  return out
end


local function materialize(value)
  if type(value) ~= "table" then
    return value
  end
  local only_key = next(value)
  local sole_key = only_key ~= nil and next(value, only_key) == nil
  if sole_key and type(value.__call) == "string" then
    local name = value.__call
    return function(...)
      M.call("action", { name = name, args = { ... } })
    end
  end
  if sole_key and type(value.__host_callback) == "string" then
    local name = value.__host_callback
    return function(...)
      M.call("host_callback", { id = name, args = { ... } })
    end
  end
  local marker = value.__noctalia_rs_bytes
  if type(marker) == "string" then
    local only = next(value)
    if only == "__noctalia_rs_bytes" and next(value, only) == nil
      and #marker % 2 == 0 and marker:match("^%x*$") ~= nil then
      return hexDecode(marker)
    end
  end
  local out = {}
  for key, item in pairs(value) do
    out[key] = materialize(item)
  end
  return out
end

local function render_node(node)
  local ctor = ui[node.kind]
  if not ctor then
    return ui.label({ text = "unknown ui node: " .. tostring(node.kind) })
  end
  local props = {}
  for key, item in pairs(node.props or {}) do
    props[key] = materialize(item)
  end
  local children = {}
  for index, child in ipairs(node.children or {}) do
    children[index] = render_node(child)
  end
  if #children == 0 then
    return ctor(props)
  end
  return ctor(props, children)
end

local function callFn(fn, ...)
  if type(fn) ~= "function" then
    return nil
  end
  local ok, result = pcall(fn, ...)
  if ok then
    return result
  end
  return nil
end
local function snapshot()
  local compositor_name = noctalia.compositor and noctalia.compositor.name
  local bar_widget = barWidget
  local nightlight_state = noctalia.nightlight and noctalia.nightlight.state
  local get_setting = noctalia.getSetting
  local get_color = noctalia.getColor
  local fixed = {
    pluginDir = callFn(noctalia.pluginDir),
    pluginDataDir = callFn(noctalia.pluginDataDir),
    compositor = { name = callFn(compositor_name) },
    setting = {},
    bar = {
      vertical = callFn(bar_widget and bar_widget.isVertical),
      output_name = callFn(bar_widget and bar_widget.outputName),
    },
    colors = {},
  }
  for _, path in ipairs(SETTING_PATHS) do
    fixed.setting[path] = callFn(get_setting, path)
  end
  for _, role in ipairs(COLOR_ROLES) do
    fixed.colors[role] = callFn(get_color, role)
  end
  return {
    now_ms = callFn(noctalia.nowMs) or 0,
    dark = callFn(noctalia.isDarkMode),
    outputs = callFn(noctalia.outputs),
    focused_output_name = callFn(noctalia.focusedOutputName),
    clipboard = callFn(noctalia.clipboardText),
    calendar = callFn(noctalia.calendarEvents),
    media = callFn(noctalia.mediaPlayer),
    stats = callFn(noctalia.systemStats),
    nightlight = callFn(nightlight_state),
  }, fixed
end

local function sameValue(left, right)
  if left == right then return true end
  if type(left) ~= "table" or type(right) ~= "table" then return false end
  for key, value in pairs(left) do
    if not sameValue(value, right[key]) then return false end
  end
  for key in pairs(right) do
    if left[key] == nil then return false end
  end
  return true
end

local function mergeHost(fixed, live)
  local host = {}
  for key, value in pairs(fixed) do host[key] = value end
  for key, value in pairs(live) do host[key] = value end
  return host
end

local function resolve(root, path)
  local value = ROOTS[root]
  if not value then
    return nil
  end
  for _, part in ipairs(path) do
    if type(value) ~= "table" then
      return nil
    end
    value = value[part]
  end
  return value
end
local function call_host(root, path, args)
  local target = resolve(root, path)
  if type(target) ~= "function" then
    return false, "unknown host call: " .. tostring(root) .. "." .. table.concat(path or {}, ".")
  end
  local values = {}
  for index, value in ipairs(args or {}) do
    values[index] = materialize(value)
  end
  return pcall(target, table.unpack(values))
end


local handlers = {
  log = function(op) noctalia.log(op.message) end,
  notify = function(op) noctalia.notify(op.title, op.body, op.options) end,
  notify_error = function(op) noctalia.notifyError(op.title, op.body, op.options) end,
  set_interval = function(op) timer_base(op.ms) end,
  timer_start = function(op)
    timer_start(op.handle, op.ms, materialize(op.callback), op.recurring == true)
  end,
  timer_cancel = function(op) timer_cancel(op.handle) end,
  state_set = function(op) noctalia.state.set(op.key, op.value) end,
  toggle_panel = function(op) noctalia.togglePanel(op.id) end,
  open_settings = function(op) noctalia.openSettings() end,
  bar_text = function(op) barWidget.setText(op.text) end,
  bar_color = function(op) barWidget.setColor(op.role) end,
  bar_visible = function(op) barWidget.setVisible(op.visible) end,
  bar_tooltip = function(op) barWidget.setTooltip(op.value) end,
  bar_image = function(op)
    barWidget.setImage(op.path, op.preserve, op.width, op.height)
  end,
  bar_render = function(op) barWidget.render(render_node(op.tree)) end,
  panel_render = function(op) panel.render(render_node(op.tree)) end,
  desktop_widget_render = function(op)
    desktopWidget.render(render_node(op.tree))
  end,
  launcher_results = function(op) launcher.setResults(op.text, op.rows) end,
  layer_show = function(op) noctalia.layer.show(op.id) end,
  layer_hide = function(op) noctalia.layer.hide(op.id) end,
  layer_render = function(op) layer.render(render_node(op.tree)) end,
  layer_configure = function(op) noctalia.layer.configure(op.id, op.props) end,
  remove_file = function(op) noctalia.removeFile(op.path) end,
  host_call = function(op)
    if op.root == "__noctalia_rs" and op.path[1] == "httpStreamStop" then
      local handle = handles[op.args[1]]
      if handle then
        handles[op.args[1]] = nil
        handle.stop()
      end
      return
    end
    local ok, err = call_host(op.root, op.path, op.args)
    if not ok then
      noctalia.log(tostring(err))
    end
  end,
  query = function(op)
    local ok, value, err = call_host(op.root, op.path, op.args)
    local response = { ok = ok, value = value, error = err }
    if op.root == "noctalia" and op.path[1] == "httpStream" and ok then
      handles[op.id] = value
      response.value = op.id
      response.error = nil
    end
    if not ok then
      response.value = nil
      response.error = tostring(value)
    end
    local encoded = noctalia.json.encode(encodeBytes(response))
    if encoded then
      local temporary = op.response .. ".pending"
      local written, write_err = noctalia.writeFile(temporary, encoded)
      if written then
        written, write_err = noctalia.renameFile(temporary, op.response)
      end
      if not written then
        noctalia.removeFile(temporary)
        noctalia.log("noctalia bridge: query response failed: " .. tostring(write_err))
      end
    end
  end,
}

local function shellQuote(value)
  return "'" .. tostring(value):gsub("'", "'\\''") .. "'"
end

local function writeRequest(request)
  sequence += 1
  local target = REQUEST_DIR .. "/" .. string.format("%012d", sequence) .. ".json"
  local host, fixed = snapshot()
  M.host = mergeHost(fixed, host)
  request.host = host
  local sends_fixed = not fixed_sent or not sameValue(fixed, fixed_host)
  if sends_fixed then
    request.host_fixed = fixed
  end
  -- Written in place. The helper wakes on the create and retries a truncated
  -- payload, so the round trip overlaps the write instead of waiting for a
  -- rename to publish the file.
  local ok, err = noctalia.writeFile(target, noctalia.json.encode(encodeBytes(request)))
  if sends_fixed then
    -- A write that failed never reached the helper, so the fixed part has to
    -- travel again even though it was built once.
    fixed_sent = ok == true
    if fixed_sent then
      fixed_host = fixed
    end
  end
  if not ok then
    noctalia.removeFile(target)
    noctalia.log("noctalia bridge: spool write failed: " .. tostring(err))
  end
end

local function flushPending()
  if not boot then
    return
  end
  local queued = pending
  pending = {}
  for _, request in ipairs(queued) do
    request.boot = boot
    writeRequest(request)
  end
end

local function onLine(line)
  local ok, message = pcall(noctalia.json.decode, line)
  if not ok or type(message) ~= "table" then
    return
  end
  if message.control == "ready" then
    -- A fresh helper has no cached fixed snapshot.
    fixed_sent = false
    if boot ~= nil and boot ~= message.boot then
      -- The helper restart restarts its timer ids from 1, so stale local
      -- timers could replace or suppress the new ones.
      timers = {}
      cancelled = {}
      due_handles = {}
      apply_tick(timer_base_ms)
    end
    boot = message.boot
    REQUEST_DIR = message.spool or SPOOL_DIR
    flushPending()
    return
  end
  if message.control == "error" then
    -- The helper may have rejected the request that carried the fixed part,
    -- so it has to travel again with the next one.
    fixed_sent = false
    noctalia.log("noctalia bridge: " .. tostring(message.message))
    return
  end
  if message.control ~= nil then
    return
  end
  if type(message.op) ~= "string" then
    return
  end
  local handler = handlers[message.op]
  if handler then
    handler(message)
  else
    print("noctalia-rs: dropping unknown op " .. message.op)
  end
end

local function startStream()
  if stream_started then
    return
  end

  if noctalia.mkdirAll then
    noctalia.mkdirAll(SPOOL_DIR)
  end
  local command = shellQuote(BIN)
    .. " serve "
    .. shellQuote(DATA_DIR)
    .. " "
    .. shellQuote(SPOOL_DIR)
  local loop = "while kill -0 \"$PPID\" 2>/dev/null; do "
    .. command
    .. "; sleep 0.2; done"
  if noctalia.runStream(loop, onLine) then
    stream_started = true
  else
    noctalia.log("noctalia bridge: could not start persistent helper")
  end
end

function M.call(event, payload)
  timer_tick(false)
  if not boot then startStream() end
  table.insert(pending, {
    entry = M.entry,
    event = event,
    payload = payload or {},
    config = M.config,
    state = M.state,
  })
  flushPending()
end

function M.setup(entry, configKeys)
  M.entry = entry
  SPOOL_DIR = DATA_DIR .. "/.noctalia-rs/spool/" .. safeName(entry) .. "-" .. RUNTIME_ID
  M.config = {}
  for _, key in ipairs(configKeys) do
    M.config[key] = noctalia.getConfig(key)
  end
  M.state = noctalia.state.get(STATE_KEY) or {}
  local host, fixed = snapshot()
  M.host = mergeHost(fixed, host)
  startStream()
end

function M.watch_state(rerender)
  noctalia.state.watch(STATE_KEY, function(value)
    M.state = value or {}
    rerender()
  end)
end

function M.query(text)
  M.last_query = text
  M.call("query", { text = text })
end

function M.rerender_query(source)
  if M.last_query ~= nil then
    M.call("query", { text = M.last_query, source = source or "state" })
  end
end

return M
